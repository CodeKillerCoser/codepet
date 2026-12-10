use super::*;
use crate::recent_conversations::{self as feed, Identity, ViewKey};
use codepet_provider_sdk::conversation_query::EnumerationProgress;
use std::collections::BTreeSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type Active = BTreeMap<Identity, (gateway::ConversationStatus, String)>;
type Unread = BTreeMap<Identity, gateway::ConversationReadState>;

#[derive(Default)]
struct BuildSummaries {
    rows: BTreeMap<Identity, gateway::Conversation>,
    checked: BTreeSet<Identity>,
    ordered: Option<OrderedBuild>,
}

struct OrderedBuild {
    active: Active,
    unread_ids: BTreeSet<Identity>,
    rows: Vec<gateway::Conversation>,
    tail: Option<feed::RecentTail>,
    boundary: Option<u64>,
}

fn uses_shared_sqlite_read_state(plugin_id: &str) -> bool {
    matches!(
        plugin_id,
        "dev.codepet.codex" | "dev.codepet.claude" | "dev.codepet.opencode"
    )
}

impl ProviderGatewayService {
    pub(super) async fn provider_uses_native_read_state(
        &self,
        provider_id: &str,
    ) -> Result<bool, gateway::ProtocolError> {
        if self.conversation_state.path().is_none() {
            return Ok(false);
        }
        let runtime = self
            .gateway_providers(None)
            .await?
            .into_iter()
            .find(|runtime| runtime.summary.id == provider_id);
        Ok(runtime.is_some_and(|runtime| runtime.provider_mark_read))
    }

    pub(super) async fn conversation_list_for_scope(
        &self,
        scope: &str,
        request: gateway::ConversationListRequest,
    ) -> Result<gateway::ConversationListResponse, gateway::ProtocolError> {
        let project_provider_id = match &request.project_filter {
            gateway::ConversationProjectFilter::ConversationProjectFilterProject(filter) => {
                validate_gateway_resource(&filter.project)?;
                Some(filter.project.provider_id.as_str())
            }
            _ => None,
        };
        if project_provider_id.is_some_and(|id| id != request.provider_id) {
            return Err(gateway::ProtocolError {
                code: "mismatched_provider_route".to_string(),
                message: "conversation project filter must target the requested Provider"
                    .to_string(),
                retryable: false,
                details: None,
            });
        }
        let route = self.resolve_provider_route(&request.provider_id).await?;
        let native_read_state = self
            .provider_uses_native_read_state(&request.provider_id)
            .await?;
        let host_read_state = !native_read_state
            || uses_shared_sqlite_read_state(&route.provider_plugin_id);
        let project_filter = self.resolve_project_filter(request.project_filter).await?;
        let snapshot_cursor = self.current_event_cursor();
        let response = self
            .manager
            .conversation_list(provider::ConversationListRequest {
                route,
                cursor: request.cursor,
                limit: request.limit,
                project_filter,
                query: None,
                reader_scope: native_read_state.then(|| scope.to_owned()),
            })
            .await
            .map_err(gateway_error)?;
        let mut conversations = Vec::with_capacity(response.conversations.len());
        for conversation in response.conversations {
            let provider_read_state = conversation.read_state.clone();
            let mut conversation = project_provider_conversation(conversation, &[]);
            if host_read_state {
                self.observe_conversation_summary(&conversation)?;
            }
            if let Some(read_state) = provider_read_state {
                conversation.read_state = Some(read_state);
            } else if host_read_state {
                self.conversation_state
                    .decorate(scope, &mut conversation)
                    .map_err(gateway_error)?;
            }
            conversations.push(conversation);
        }
        Ok(gateway::ConversationListResponse {
            conversations,
            page_info: gateway::PageInfo {
                next_cursor: response.page_info.next_cursor,
            },
            snapshot_cursor,
        })
    }

    pub(super) async fn conversation_search_for_scope(
        &self,
        scope: &str,
        request: gateway::ConversationSearchRequest,
    ) -> Result<gateway::ConversationSearchResponse, gateway::ProtocolError> {
        if request.search_term.trim().is_empty() {
            return Err(gateway::ProtocolError {
                code: "invalid_request".to_string(),
                message: "conversation.search requires a non-empty searchTerm".to_string(),
                retryable: false,
                details: None,
            });
        }
        let snapshot_cursor = self.current_event_cursor();
        let route = self.resolve_provider_route(&request.provider_id).await?;
        let native_read_state = self
            .provider_uses_native_read_state(&request.provider_id)
            .await?;
        let host_read_state = !native_read_state
            || uses_shared_sqlite_read_state(&route.provider_plugin_id);
        let response = self
            .manager
            .conversation_search(provider::ConversationSearchRequest {
                route,
                search_term: request.search_term,
                cursor: request.cursor,
                limit: request.limit,
            })
            .await
            .map_err(gateway_error)?;
        let mut conversations = Vec::with_capacity(response.conversations.len());
        for conversation in response.conversations {
            let provider_read_state = conversation.read_state.clone();
            let mut conversation = project_provider_conversation(conversation, &[]);
            if host_read_state {
                self.observe_conversation_summary(&conversation)?;
            }
            if let Some(read_state) = provider_read_state {
                conversation.read_state = Some(read_state);
            } else if host_read_state {
                self.conversation_state
                    .decorate(scope, &mut conversation)
                    .map_err(gateway_error)?;
            }
            conversations.push(conversation);
        }
        Ok(gateway::ConversationSearchResponse {
            conversations,
            page_info: gateway::PageInfo {
                next_cursor: response.page_info.next_cursor,
            },
            snapshot_cursor,
        })
    }

    pub(super) async fn conversation_get_for_scope(
        &self,
        scope: &str,
        request: gateway::ConversationGetRequest,
    ) -> Result<gateway::ConversationGetResponse, gateway::ProtocolError> {
        let initial_page = request.cursor.is_none();
        let snapshot_cursor = self.current_event_cursor();
        let provider_id = request.conversation.provider_id.clone();
        let conversation = self.resolve_resource(request.conversation).await?;
        let native_read_state = self.provider_uses_native_read_state(&provider_id).await?;
        let host_read_state = !native_read_state
            || uses_shared_sqlite_read_state(&conversation.provider_plugin_id);
        let response = self
            .manager
            .conversation_get(provider::ConversationGetRequest {
                conversation,
                cursor: request.cursor,
                limit: request.limit,
            })
            .await
            .map_err(gateway_error)?;
        let provider_read_state = response.conversation.read_state.clone();
        let mut conversation = project_provider_conversation(response.conversation, &response.items);
        let items = response.items;
        if host_read_state {
            self.observe_conversation_summary(&conversation)?;
            if self
                .conversation_state
                .observe_detail(&conversation.resource, &items)
                .map_err(gateway_error)?
                .is_some()
            {
                self.invalidate_recent(&conversation.resource.provider_id)?;
            }
        }
        if let Some(read_state) = provider_read_state {
            conversation.read_state = Some(read_state);
        } else if host_read_state {
            self.conversation_state
                .decorate(scope, &mut conversation)
                .map_err(gateway_error)?;
        }
        let turns = if initial_page {
            Some(
                self.conversation_state
                    .recent_turn_failures(&conversation.resource)
                    .map_err(gateway_error)?,
            )
        } else {
            None
        };
        Ok(gateway::ConversationGetResponse {
            turns,
            conversation,
            items,
            page_info: response.page_info.map(|page_info| gateway::PageInfo {
                next_cursor: page_info.next_cursor,
            }),
            snapshot_cursor,
        })
    }

    pub(super) async fn mark_read_for_scope(
        &self,
        scope: &str,
        request: gateway::ConversationMarkReadRequest,
    ) -> Result<gateway::ConversationMarkReadResponse, gateway::ProtocolError> {
        validate_gateway_resource(&request.conversation)?;
        let provider_id = request.conversation.provider_id.clone();
        let read_state = if self.provider_uses_native_read_state(&provider_id).await? {
            let conversation = self.resolve_resource(request.conversation).await?;
            self.manager
                .conversation_mark_read(provider::ConversationMarkReadRequest {
                    conversation,
                    reader_scope: scope.to_owned(),
                    observed_activity_version: request.observed_activity_version,
                })
                .await
                .map_err(gateway_error)?
                .read_state
        } else {
            self.conversation_state
                .mark_read(
                    scope,
                    &request.conversation,
                    &request.observed_activity_version,
                )
                .map_err(gateway_error)?
        };
        self.invalidate_recent(&provider_id)?;
        Ok(gateway::ConversationMarkReadResponse { read_state })
    }

    pub(super) fn invalidate_recent(
        &self,
        provider_id: &str,
    ) -> Result<(), gateway::ProtocolError> {
        let mut snapshots = self.recent.lock().map_err(|_| gateway_state_error())?;
        if snapshots.is_tracked(provider_id) {
            snapshots.invalidate_source(provider_id);
        }
        Ok(())
    }

    pub(super) fn publish_recent_invalidations(&self) -> Result<(), gateway::ProtocolError> {
        let changes = self
            .recent
            .lock()
            .map_err(|_| gateway_state_error())?
            .take_invalidations(now_ms());
        for (provider_id, revision) in changes {
            self.events
                .publish(gateway::ProtocolEvent::ConversationRecentChanged {
                    jsonrpc: "2.0".into(),
                    params: gateway::ProtocolEventParams {
                        event_cursor: event_cursor(0),
                        payload: gateway::ConversationRecentChangedEvent {
                            provider_id,
                            revision,
                        },
                    },
                })?;
        }
        Ok(())
    }

    pub(super) async fn conversation_recent_for_scope(
        &self,
        scope: &str,
        request: gateway::ConversationRecentRequest,
    ) -> Result<gateway::ConversationRecentResponse, gateway::ProtocolError> {
        let started = std::time::Instant::now();
        let provider_id = request.provider_id.clone();
        let result = recent_with_budget(self.conversation_recent_inner(scope, request), Duration::from_secs(25)).await;
        eprintln!("{}", serde_json::json!({"name":"gateway.conversation.recent","providerId":provider_id,
            "elapsedMs":started.elapsed().as_millis(),"returned":result.as_ref().map(|page|page.conversations.len()).unwrap_or(0),
            "outcome":result.as_ref().err().map(|error|error.code.as_str()).unwrap_or("ok")}));
        result
    }

    async fn conversation_recent_inner(
        &self,
        scope: &str,
        request: gateway::ConversationRecentRequest,
    ) -> Result<gateway::ConversationRecentResponse, gateway::ProtocolError> {
        if scope.trim().is_empty() {
            return Err(feed::error(
                "invalid_caller_scope",
                "Recent requires an authenticated reader scope",
                false,
            ));
        }
        // A memory-only Host and a child process cannot share one read authority.
        if self.conversation_state.path().is_none() {
            return Err(feed::error(
                "unsupported",
                "Recent requires shared persistent reading state",
                false,
            ));
        }
        let runtime = self
            .gateway_providers(None)
            .await?
            .into_iter()
            .find(|runtime| runtime.summary.id == request.provider_id)
            .ok_or_else(|| feed::error("unknown_provider", "Unknown recent Provider", false))?;
        if !runtime
            .capabilities
            .methods
            .contains(&gateway::GatewayCapability::ConversationRecent)
        {
            return Err(feed::error(
                "unsupported",
                "Provider cannot enumerate complete recent candidates",
                false,
            ));
        }
        let key = ViewKey {
            provider_id: request.provider_id.clone(),
            reader_scope: scope.to_owned(),
            generation: runtime.summary.runtime.generation.unwrap_or(0),
        };
        // Start observing before any Provider query, including an empty or failed
        // initial feed. Legacy clients that never request recent gain no new traffic.
        self.recent
            .lock()
            .map_err(|_| gateway_state_error())?
            .track(&key.provider_id);
        if let Some(page) = self
            .recent
            .lock()
            .map_err(|_| gateway_state_error())?
            .page_with_fence(
                &key,
                request.cursor.as_deref(),
                request.limit,
                now_ms(),
                Some(self.current_event_cursor()),
            )?
        {
            return Ok(response(page));
        }
        let build_lock = {
            let mut builds = self.recent_builds.lock().await;
            builds.retain(|_, lock| lock.strong_count() > 0);
            match builds.get(&key).and_then(std::sync::Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(AsyncMutex::new(()));
                    builds.insert(key.clone(), Arc::downgrade(&lock));
                    lock
                }
            }
        };
        let _building = build_lock.lock().await;
        if let Some(page) = self
            .recent
            .lock()
            .map_err(|_| gateway_state_error())?
            .page_with_fence(
                &key,
                request.cursor.as_deref(),
                request.limit,
                now_ms(),
                Some(self.current_event_cursor()),
            )?
        {
            return Ok(response(page));
        }
        let state = self.conversation_state.clone();
        let reader = scope.to_owned();
        tokio::task::spawn_blocking(move || state.ensure_client(&reader))
            .await.map_err(|_| gateway_state_error())?.map_err(gateway_error)?;
        let _capacity = self
            .recent_concurrency
            .acquire()
            .await
            .map_err(|_| gateway_state_error())?;
        let pending = self.recent.lock().map_err(|_| gateway_state_error())?.pending_tail(&key, request.cursor.as_deref(), request.limit)?;
        if let Some((tail, needed)) = pending {
            let epoch = self.recent.lock().map_err(|_| gateway_state_error())?.epoch(&key.provider_id);
            let (rows, tail) = match self.collect_recent_tail(&runtime.route, scope, tail, needed).await {
                Ok(page) => page,
                Err(error) if error.code == "invalid_cursor" || error.code == "conversation_cursor_expired" => {
                    self.recent.lock().map_err(|_| gateway_state_error())?.invalidate(&key.provider_id);
                    return Err(feed::error("recent_cursor_expired", "Provider list cursor expired; fetch a new recent first page", false));
                }
                Err(error) => return Err(error),
            };
            let mut snapshots = self.recent.lock().map_err(|_| gateway_state_error())?;
            snapshots.append(&key, epoch, rows, tail, now_ms())?;
            return snapshots.page_with_fence(&key, request.cursor.as_deref(), request.limit, now_ms(), Some(self.current_event_cursor()))?.map(response).ok_or_else(changed);
        }
        // Bounded internal concurrency: one sequential enumeration per build, one build
        // per view. Dropping this future cancels the outstanding RPC and no snapshot installs.
        let mut resolved = BuildSummaries::default();
        let mut previous_source_epoch = None;
        for attempt in 0..3 {
            let started = now_ms();
            let (epoch, source_epoch) = {
                let snapshots = self.recent.lock().map_err(|_| gateway_state_error())?;
                (snapshots.epoch(&key.provider_id), snapshots.source_epoch(&key.provider_id))
            };
            let fence = self.current_event_cursor();
            // Establishing read baselines can require a new attention snapshot,
            // but must not repeat every native lookup. Reuse only within this
            // build; any intervening source change disqualifies the objects.
            // Our own recentChanged hints do not restart native disk lookups.
            if previous_source_epoch.is_some_and(|previous| previous != source_epoch) {
                resolved = BuildSummaries::default();
            }
            previous_source_epoch = Some(source_epoch);
            let collected = self.collect_recent(&runtime.route, scope, started, request.limit.unwrap_or(20) as usize, runtime.provider_ordered_ids, &mut resolved).await;
            let (rows, boundary_at, tail) = match collected {
                Ok(rows) => rows,
                Err(error) => {
                    // A failed completeness check also disqualifies older cached views.
                    // Do not evict a newer view already installed after an observed event.
                    let mut snapshots = self.recent.lock().map_err(|_| gateway_state_error())?;
                    if snapshots.epoch(&key.provider_id) == epoch {
                        snapshots.invalidate(&key.provider_id);
                    }
                    if error.code == "recent_snapshot_changed" && attempt < 2 {
                        continue;
                    }
                    return Err(error);
                }
            };
            let current = self
                .gateway_providers(None)
                .await?
                .into_iter()
                .find(|runtime| runtime.summary.id == key.provider_id);
            if !current.is_some_and(|runtime| {
                runtime.summary.runtime.generation == Some(key.generation)
                    && runtime
                        .capabilities
                        .methods
                        .contains(&gateway::GatewayCapability::ConversationRecent)
            }) {
                let mut snapshots = self.recent.lock().map_err(|_| gateway_state_error())?;
                if snapshots.epoch(&key.provider_id) == epoch {
                    snapshots.invalidate(&key.provider_id);
                }
                return Err(feed::error(
                    "recent_snapshot_changed",
                    "Provider generation or capabilities changed",
                    true,
                ));
            }
            let mut snapshots = self.recent.lock().map_err(|_| gateway_state_error())?;
            match snapshots.install(
                key.clone(),
                epoch,
                rows,
                boundary_at,
                fence.clone(),
                now_ms(),
            ) {
                Ok(()) => {
                    snapshots.set_tail(&key, tail);
                    return snapshots
                        .page_with_fence(&key, None, request.limit, now_ms(), Some(fence))?
                        .map(response)
                        .ok_or_else(changed)
                }
                Err(error) if error.code == "recent_snapshot_changed" && attempt < 2 => continue,
                Err(error) => return Err(error),
            }
        }
        Err(changed())
    }

    async fn collect_recent(
        &self,
        route: &provider::ProviderInstanceRoute,
        scope: &str,
        now: u64,
        limit: usize,
        ordered_ids: bool,
        resolved: &mut BuildSummaries,
    ) -> Result<(Vec<gateway::Conversation>, Option<u64>, Option<feed::RecentTail>), gateway::ProtocolError> {
        let (active, unread) = tokio::try_join!(self.collect_active(route), self.collect_unread(route, scope))?;
        if ordered_ids && active.len().max(unread.len()) <= 10000 {
            return self.collect_ordered_recent(route, scope, now, limit, active, unread, resolved).await;
        }
        let missing: BTreeSet<_> = active
            .keys()
            .chain(unread.keys())
            .filter(|id| !resolved.checked.contains(*id))
            .cloned()
            .collect();
        let missing: Vec<_> = missing.into_iter().map(|(_, native)| native).collect();
        for batch in missing.chunks(100) {
            let fetched = self
                .collect_summaries(
                    route,
                    scope,
                    provider::ConversationListQuery::ConversationIdsQuery(
                        provider::ConversationIdsQuery {
                            kind: provider::ConversationIdsQueryKind::Ids,
                            ids: batch.to_vec(),
                            order_by_updated_at: None,
                        },
                    ),
                )
                .await?;
            resolved.rows.extend(fetched);
            resolved.checked.extend(batch.iter().map(|id| (route.provider_instance_id.clone(), id.clone())));
        }
        let state = self.conversation_state.clone();
        let snapshots = self.recent.clone();
        let owned_scope = scope.to_owned();
        let provider_id = route.provider_instance_id.clone();
        let mut rows: Vec<_> = resolved.rows.iter()
            .filter(|(id, _)| active.contains_key(*id) || unread.contains_key(*id))
            .map(|(_, row)| row.clone()).collect();
        // File lock/JSON/atomic replacement stays off the async control-message workers.
        // Invalidate inside the operation even if its awaiting client disconnects.
        let rows = tokio::task::spawn_blocking(move || -> Result<_, gateway::ProtocolError> {
            if state
                .observe_and_decorate_summaries(&owned_scope, &mut rows)
                .map_err(gateway_error)?
            {
                snapshots
                    .lock()
                    .map_err(|_| gateway_state_error())?
                    .invalidate(&provider_id);
            }
            Ok(rows)
        })
        .await
        .map_err(|_| gateway_state_error())??;
        let mut summaries: BTreeMap<_, _> = rows
            .into_iter()
            .map(|row| (feed::identity(&row), row))
            .collect();
        // Revision is stable within each enumeration, but may be a fresh nonce for
        // each new snapshot. Compare complete facts across enumerations, not nonce equality.
        if active != self.collect_active(route).await?
            || unread != self.collect_unread(route, scope).await?
        {
            return Err(changed());
        }
        for (id, (status, _)) in &active {
            if let Some(summary) = summaries.get_mut(id) {
                summary.status = status.clone();
            }
        }
        let active_ids = active.keys().cloned().collect();
        let excluded = summaries.keys().cloned().collect();
        let (mut rows, mut boundary) = feed::aggregate(summaries, &active_ids, &unread, now);
        let tail = feed::RecentTail { attention: Default::default(), attention_members: Default::default(), cursor: None, cutoff: now.saturating_sub(feed::RECENT_WINDOW_MS), excluded, seen_cursors: BTreeSet::new() };
        let (recent, tail) = self.collect_recent_tail(route, scope, tail, limit.saturating_sub(rows.len())).await?;
        for row in &recent {
            if let Some(expiry) = row.updated_at.and_then(|time| time.checked_add(feed::RECENT_WINDOW_MS + 1)) { boundary = Some(boundary.map_or(expiry, |old| old.min(expiry))); }
        }
        rows.extend(recent);
        Ok((rows, boundary, tail))
    }

    async fn collect_ordered_recent(&self, route: &provider::ProviderInstanceRoute, scope: &str, now: u64, limit: usize, active: Active, unread: Unread, resolved: &mut BuildSummaries) -> Result<(Vec<gateway::Conversation>, Option<u64>, Option<feed::RecentTail>), gateway::ProtocolError> {
        let unread_ids = unread.keys().filter(|id| !active.contains_key(*id)).cloned().collect::<BTreeSet<_>>();
        if let Some(cached) = &resolved.ordered {
            if cached.active == active && cached.unread_ids == unread_ids && cached.boundary.is_none_or(|expiry| now < expiry) {
                if active != self.collect_active(route).await? || unread != self.collect_unread(route, scope).await? { return Err(changed()); }
                let mut rows = cached.rows.clone();
                for row in &mut rows {
                    if let Some(state) = unread.get(&feed::identity(row)) { row.read_state = Some(state.clone()); }
                    else if let Some(state) = &mut row.read_state { state.unread = false; }
                }
                return Ok((rows, cached.boundary, cached.tail.clone()));
            }
        }
        let members: BTreeSet<_> = active.keys().chain(unread.keys()).cloned().collect();
        let mut attention = std::collections::VecDeque::new();
        for is_active in [true, false] {
            let ids = if is_active { active.keys().map(|(_, id)| id.clone()).collect::<Vec<_>>() }
                else { unread.keys().filter(|id| !active.contains_key(*id)).map(|(_, id)| id.clone()).collect() };
            if ids.is_empty() { continue; }
            let statuses = if is_active { active.iter().map(|((_, id), (status, _))| (id.clone(), status.clone())).collect() } else { BTreeMap::new() };
            let read_states = unread.iter().filter(|(id, _)| active.contains_key(*id) == is_active).map(|((_, id), state)| (id.clone(), state.clone())).collect();
            attention.push_back(feed::RecentAttention { ids, statuses, unread: read_states, cursor: None, last: None, seen_cursors: BTreeSet::new() });
        }
        let tail = feed::RecentTail { attention, attention_members: members.clone(), cursor: None,
            cutoff: now.saturating_sub(feed::RECENT_WINDOW_MS), excluded: members.clone(), seen_cursors: BTreeSet::new() };
        let (rows, tail) = self.collect_recent_tail(route, scope, tail, limit).await.map_err(|error| {
            if error.code == "invalid_cursor" || error.code == "conversation_cursor_expired" { changed() } else { error }
        })?;
        let boundary = rows.iter().filter(|row| !members.contains(&feed::identity(row))).filter_map(|row| row.updated_at.and_then(|time| time.checked_add(feed::RECENT_WINDOW_MS + 1))).min();
        resolved.ordered = Some(OrderedBuild { active: active.clone(), unread_ids, rows: rows.clone(), tail: tail.clone(), boundary });
        if active != self.collect_active(route).await? || unread != self.collect_unread(route, scope).await? { return Err(changed()); }
        Ok((rows, boundary, tail))
    }

    async fn collect_recent_tail(&self, route: &provider::ProviderInstanceRoute, scope: &str, tail: feed::RecentTail, needed: usize) -> Result<(Vec<gateway::Conversation>, Option<feed::RecentTail>), gateway::ProtocolError> {
        let (mut rows, tail) = self.read_recent_tail(route, scope, tail, needed).await?;
        let state = self.conversation_state.clone();
        let snapshots = self.recent.clone();
        let scope = scope.to_owned();
        let provider_id = route.provider_instance_id.clone();
        let rows = tokio::task::spawn_blocking(move || -> Result<_, gateway::ProtocolError> {
            if state.observe_page_summaries(&scope, &mut rows).map_err(gateway_error)? {
                snapshots.lock().map_err(|_| gateway_state_error())?.invalidate(&provider_id);
            }
            Ok(rows)
        }).await.map_err(|_| gateway_state_error())??;
        Ok((rows, tail))
    }

    async fn read_recent_tail(&self, route: &provider::ProviderInstanceRoute, scope: &str, mut tail: feed::RecentTail, needed: usize) -> Result<(Vec<gateway::Conversation>, Option<feed::RecentTail>), gateway::ProtocolError> {
        let mut rows = Vec::new();
        // This enumerates only the requested time-window page; active and unread
        // IDs have already been fetched separately and retain their higher rank.
        for _ in 0..128 {
            if rows.len() >= needed { return Ok((rows, Some(tail))); }
            if let Some(group) = tail.attention.front_mut() {
                let remaining = (needed - rows.len()).clamp(1, 100);
                let page = self.manager.conversation_list(provider::ConversationListRequest {
                    route: route.clone(), cursor: group.cursor.clone(), limit: Some(remaining as u64),
                    project_filter: provider::ConversationProjectFilter::ConversationProjectFilterAll(provider::ConversationProjectFilterAll { kind: provider::ConversationProjectFilterAllKind::All }),
                    query: Some(provider::ConversationListQuery::ConversationIdsQuery(provider::ConversationIdsQuery {
                        kind: provider::ConversationIdsQueryKind::Ids, ids: group.ids.clone(), order_by_updated_at: Some(true),
                    })), reader_scope: Some(scope.to_owned()),
                }).await.map_err(gateway_error)?;
                if page.conversations.len() > remaining { return Err(feed::error("conversation_query_incomplete", "Ordered IDs source exceeded its page limit", false)); }
                for mut row in page.conversations {
                    let id = row.resource.native_resource_id.clone();
                    if (!group.statuses.contains_key(&id) && !group.unread.contains_key(&id)) || group.last.as_ref().is_some_and(|(time, previous)| row.updated_at > *time || row.updated_at == *time && id <= *previous) {
                        return Err(feed::error("conversation_query_incomplete", "Ordered IDs source returned an out-of-query or unordered object", false));
                    }
                    group.last = Some((row.updated_at, id.clone()));
                    if let Some(status) = group.statuses.get(&id) { row.status = status.clone(); }
                    if let Some(read_state) = group.unread.get(&id) { row.read_state = Some(read_state.clone()); }
                    rows.push(row);
                }
                group.cursor = page.page_info.next_cursor;
                if let Some(cursor) = &group.cursor {
                    if !group.seen_cursors.insert(cursor.clone()) { return Err(feed::error("conversation_query_incomplete", "Ordered IDs source cursor repeated", true)); }
                } else { tail.attention.pop_front(); }
                continue;
            }
            let page = self.manager.conversation_list(provider::ConversationListRequest {
                route: route.clone(), cursor: tail.cursor.clone(), limit: Some((needed - rows.len()).clamp(1, 100) as u64),
                project_filter: provider::ConversationProjectFilter::ConversationProjectFilterAll(provider::ConversationProjectFilterAll { kind: provider::ConversationProjectFilterAllKind::All }),
                query: Some(provider::ConversationListQuery::ConversationUpdatedAfterQuery(provider::ConversationUpdatedAfterQuery { kind: provider::ConversationUpdatedAfterQueryKind::UpdatedAfter, updated_after: tail.cutoff })),
                reader_scope: Some(scope.to_owned()),
            }).await.map_err(gateway_error)?;
            for row in page.conversations {
                if !row.updated_at.is_some_and(|time| time >= tail.cutoff) { return Err(feed::error("conversation_query_incomplete", "Provider returned an out-of-query summary", false)); }
                if tail.excluded.insert(feed::identity(&row)) { rows.push(row); }
            }
            tail.cursor = page.page_info.next_cursor;
            match &tail.cursor {
                None => return Ok((rows, None)),
                Some(cursor) if !tail.seen_cursors.insert(cursor.clone()) => return Err(feed::error("conversation_query_incomplete", "Provider list cursor repeated", true)),
                _ => {}
            }
        }
        Err(feed::error("conversation_query_incomplete", "Recent page exceeded bounded source work", true))
    }

    async fn collect_active(
        &self,
        route: &provider::ProviderInstanceRoute,
    ) -> Result<Active, gateway::ProtocolError> {
        let mut result = BTreeMap::new();
        let mut progress = EnumerationProgress::default();
        let mut cursor = None;
        let mut revision = None;
        loop {
            let page = self
                .manager
                .conversation_active_list(provider::ConversationActiveListRequest {
                    route: route.clone(),
                    cursor,
                    limit: Some(100),
                })
                .await
                .map_err(gateway_error)?;
            check_revision(&mut revision, &page.revision)?;
            for row in page.conversations {
                let id = (
                    row.conversation.provider_instance_id,
                    row.conversation.native_resource_id,
                );
                let value = (row.status, row.activity_version);
                if result
                    .insert(id, value.clone())
                    .is_some_and(|old| old != value)
                {
                    return Err(changed());
                }
            }
            cursor = progress.advance(page.page_info.next_cursor)?;
            if cursor.is_none() {
                return Ok(result);
            }
            tokio::task::yield_now().await;
        }
    }

    async fn collect_unread(
        &self,
        route: &provider::ProviderInstanceRoute,
        scope: &str,
    ) -> Result<Unread, gateway::ProtocolError> {
        let mut result = BTreeMap::new();
        let mut progress = EnumerationProgress::default();
        let mut cursor = None;
        let mut revision = None;
        loop {
            let page = self
                .manager
                .conversation_unread_list(provider::ConversationUnreadListRequest {
                    route: route.clone(),
                    reader_scope: scope.to_owned(),
                    cursor,
                    limit: Some(100),
                })
                .await
                .map_err(gateway_error)?;
            check_revision(&mut revision, &page.revision)?;
            for row in page.conversations {
                if !row.read_state.unread {
                    return Err(feed::error(
                        "conversation_query_incomplete",
                        "Unread enumeration included a read resource",
                        false,
                    ));
                }
                let id = (
                    row.conversation.provider_instance_id,
                    row.conversation.native_resource_id,
                );
                if result
                    .insert(id, row.read_state.clone())
                    .is_some_and(|old| old != row.read_state)
                {
                    return Err(changed());
                }
            }
            cursor = progress.advance(page.page_info.next_cursor)?;
            if cursor.is_none() {
                return Ok(result);
            }
            tokio::task::yield_now().await;
        }
    }

    async fn collect_summaries(
        &self,
        route: &provider::ProviderInstanceRoute,
        scope: &str,
        query: provider::ConversationListQuery,
    ) -> Result<BTreeMap<Identity, gateway::Conversation>, gateway::ProtocolError> {
        let mut summaries = BTreeMap::new();
        let mut progress = EnumerationProgress::default();
        let mut cursor = None;
        loop {
            let page = self
                .manager
                .conversation_list(provider::ConversationListRequest {
                    route: route.clone(),
                    cursor,
                    limit: Some(100),
                    project_filter:
                        provider::ConversationProjectFilter::ConversationProjectFilterAll(
                            provider::ConversationProjectFilterAll {
                                kind: provider::ConversationProjectFilterAllKind::All,
                            },
                        ),
                    query: Some(query.clone()),
                    reader_scope: Some(scope.to_owned()),
                })
                .await
                .map_err(gateway_error)?;
            for summary in page.conversations {
                let allowed = match &query {
                    provider::ConversationListQuery::Unrecognized(_) => false,
                    provider::ConversationListQuery::ConversationUpdatedAfterQuery(query) => {
                        summary
                            .updated_at
                            .is_some_and(|updated| updated >= query.updated_after)
                    }
                    provider::ConversationListQuery::ConversationIdsQuery(query) => {
                        query.ids.contains(&summary.resource.native_resource_id)
                    }
                };
                if !allowed {
                    return Err(feed::error(
                        "conversation_query_incomplete",
                        "Provider returned an out-of-query summary",
                        false,
                    ));
                }
                if summaries
                    .insert(feed::identity(&summary), summary.clone())
                    .is_some_and(|old| old != summary)
                {
                    return Err(changed());
                }
            }
            cursor = progress.advance(page.page_info.next_cursor)?;
            if cursor.is_none() {
                return Ok(summaries);
            }
            tokio::task::yield_now().await;
        }
    }
}

async fn recent_with_budget<T>(work: impl std::future::Future<Output = Result<T, gateway::ProtocolError>>, budget: Duration) -> Result<T, gateway::ProtocolError> {
    tokio::time::timeout(budget, work).await.map_err(|_| feed::error(
        "recent_query_timeout", "Recent query exceeded its time budget; retry the query", true,
    ))?
}

fn check_revision(
    revision: &mut Option<String>,
    received: &str,
) -> Result<(), gateway::ProtocolError> {
    if received.is_empty()
        || revision
            .as_deref()
            .is_some_and(|revision| revision != received)
    {
        return Err(changed());
    }
    *revision = Some(received.to_owned());
    Ok(())
}

fn response(page: feed::Page) -> gateway::ConversationRecentResponse {
    gateway::ConversationRecentResponse {
        conversations: page.conversations,
        page_info: gateway::PageInfo {
            next_cursor: page.next_cursor,
        },
        revision: page.revision,
        snapshot_cursor: page.snapshot_cursor,
    }
}

fn changed() -> gateway::ProtocolError {
    feed::error(
        "recent_snapshot_changed",
        "Recent candidates changed during collection",
        true,
    )
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis()
        .min(u64::MAX as u128) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn recent_budget_cancels_the_whole_build_without_hiding_errors() {
        struct Dropped(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) { self.0.store(true, std::sync::atomic::Ordering::SeqCst); }
        }
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let guard = Dropped(dropped.clone());
        let work = async move {
            let _guard = guard;
            std::future::pending::<Result<(), gateway::ProtocolError>>().await
        };
        assert_eq!(recent_with_budget(work, Duration::from_millis(10)).await.unwrap_err().code, "recent_query_timeout");
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(recent_with_budget(async { Err::<(), _>(changed()) }, Duration::from_secs(1)).await.unwrap_err().code, "recent_snapshot_changed");
    }

    #[test]
    fn recent_advertisement_requires_every_complete_atom() {
        let capabilities: provider::ProviderCapabilities = serde_json::from_value(serde_json::json!({
            "revision":"native", "extensions":[],
            "methods":["conversation.list","conversation.active.list","conversation.unread.list","conversation.markRead"],
            "conversationListQuery":{"updatedAfter":true,"ids":true},
        })).unwrap();
        let supported = |capabilities: &provider::ProviderCapabilities| {
            map_capabilities(capabilities)
                .methods
                .contains(&gateway::GatewayCapability::ConversationRecent)
        };
        assert!(supported(&capabilities));
        for required in &capabilities.methods {
            let mut missing = capabilities.clone();
            missing.methods.retain(|method| method != required);
            assert!(!supported(&missing));
        }
        for query in [
            None,
            Some(provider::ConversationListQueryCapabilities {
                updated_after: false,
                ids: true,
                ordered_ids: None,
            }),
            Some(provider::ConversationListQueryCapabilities {
                updated_after: true,
                ids: false,
                ordered_ids: None,
            }),
        ] {
            let mut missing = capabilities.clone();
            missing.conversation_list_query = query;
            assert!(!supported(&missing));
        }
    }

    #[test]
    fn enumeration_revision_must_be_nonempty_and_constant_within_pages() {
        let mut revision = None;
        assert!(check_revision(&mut revision, "").is_err());
        check_revision(&mut revision, "one-snapshot").unwrap();
        check_revision(&mut revision, "one-snapshot").unwrap();
        assert_eq!(
            check_revision(&mut revision, "another-snapshot")
                .unwrap_err()
                .code,
            "recent_snapshot_changed"
        );
    }
}
