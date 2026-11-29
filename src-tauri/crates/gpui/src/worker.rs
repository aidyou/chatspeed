//! Isolated Tokio thread for runtime requests and authenticated workflow streams.
use crate::{
    chimes::{self, NotificationState},
    model::{Model, PAGE_LIMIT},
    native,
    types::*,
};
use chatspeed_contracts::{ErrorReason, WorkflowStartRequest};
use chatspeed_runtime_client::{user_error_message, ClientError, RuntimeClient};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    thread::JoinHandle,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};

fn automation_request(action: AutomationAction) -> (&'static str, Value) {
    match action {
        AutomationAction::Enable => ("enable", json!({})),
        AutomationAction::Disable => ("disable", json!({})),
        AutomationAction::Run => ("run", json!({})),
        AutomationAction::Delete => ("delete", json!({"confirm": true})),
    }
}

#[test]
fn automation_delete_requires_explicit_confirmation_payload() {
    assert_eq!(automation_request(AutomationAction::Delete), ("delete", json!({"confirm": true})));
    assert_eq!(automation_request(AutomationAction::Run), ("run", json!({})));
}

fn decode_rewind_response(value: Value) -> Result<bool, String> {
    #[derive(serde::Deserialize)]
    struct Response {
        deleted: bool,
    }

    serde_json::from_value::<Response>(value)
        .map(|response| response.deleted)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
#[test]
fn rewind_response_uses_runtime_deleted_field() {
    assert_eq!(decode_rewind_response(json!({"deleted": true})), Ok(true));
    assert_eq!(decode_rewind_response(json!({"deleted": false})), Ok(false));
    assert!(decode_rewind_response(json!({})).is_err());
    assert!(decode_rewind_response(json!({"deleted": "true"})).is_err());
}

/// Owns shutdown: dropping the window cancels all network futures and joins its thread.
pub struct Worker {
    pub commands: mpsc::Sender<Command>,
    pub updates: mpsc::Receiver<Update>,
    sidebar_collapsed: Option<watch::Sender<Option<bool>>>,
    chat_hub_width: Option<watch::Sender<Option<f32>>>,
    geometry: Option<watch::Sender<Vec<(&'static str, Value)>>>,
    child: watch::Sender<Option<(u64, u64, String)>>,
    stop: watch::Sender<bool>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn set_child(&self, target: Option<(u64, u64, String)>) {
        self.child.send_replace(target);
    }

    pub fn save_geometry(&self, values: Vec<(&'static str, Value)>) {
        if let Some(tx) = &self.geometry {
            tx.send_replace(values);
        }
    }
    pub fn save_sidebar(&self, collapsed: bool) -> bool {
        self.sidebar_collapsed.as_ref().is_some_and(|tx| tx.send(Some(collapsed)).is_ok())
    }

    /// Persists the splitter width after a drag ends.
    pub fn save_chat_hub_width(&self, width: f32) -> bool {
        self.chat_hub_width
            .as_ref()
            .is_some_and(|tx| tx.send(Some(width)).is_ok())
    }

    pub fn start(options: Options) -> std::io::Result<Self> {
        if let Some(path) = &options.metrics {
            crate::metrics::Metrics::prepare(path)?;
            crate::metrics::Metrics {
                started: Some(Instant::now()),
                ..Default::default()
            }
            .emit(Some(path))?;
        }
        let (commands, rx) = mpsc::channel(16);
        let (tx, updates) = mpsc::channel(128);
        let (stop, mut stopped) = watch::channel(false);
        let stop_on_exit = stop.clone();
        let (sidebar_collapsed, mut sidebar) = watch::channel(None);
        let (chat_hub_width, mut chat_hub_width_rx) = watch::channel::<Option<f32>>(None);
        let (geometry, mut bounds) = watch::channel(Vec::<(&'static str, Value)>::new());
        let (child, mut child_target) = watch::channel::<Option<(u64, u64, String)>>(None);
        let child_options = options.clone();
        let child_tx = tx.clone();
        let geometry_options = options.clone();
        let width_options = options.clone();
        let prefs_options = options.clone();
        let prefs_tx = tx.clone();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let thread = std::thread::Builder::new()
            .name("gpui-io".into())
            .spawn(move || {
                runtime.block_on(async move {
                    let writer = tokio::spawn(async move {
                        while sidebar.changed().await.is_ok() {
                            let value = *sidebar.borrow_and_update();
                            if let Some(collapsed) = value.filter(|_| !prefs_options.demo) {
                                let result = tokio::time::timeout(Duration::from_secs(2), native::data_command(
                                    &prefs_options, "set_config",
                                    json!({"key": "gpui_workflow_sidebar_collapsed", "value": collapsed}),
                                )).await;
                                if !matches!(result, Ok(Ok(_))) {
                                    let _ = prefs_tx.try_send(Update {
                                        generation: 0, queued: Instant::now(), queue_depth: 0,
                                        kind: UpdateKind::Error(rust_i18n::t!("sidebar_save_failed").into_owned()),
                                    });
                                }
                            }
                        }
                    });
                    let geometry_writer = tokio::spawn(async move {
                        while bounds.changed().await.is_ok() {
                            while matches!(tokio::time::timeout(Duration::from_millis(300), bounds.changed()).await, Ok(Ok(()))) {}
                            let values = bounds.borrow_and_update().clone();
                            if !geometry_options.demo {
                                for (key, value) in values {
                                    let _ = tokio::time::timeout(Duration::from_millis(750), native::data_command(
                                        &geometry_options, "set_config", json!({"key": key, "value": value}),
                                    )).await;
                                }
                            }
                        }
                    });
                    let width_writer = tokio::spawn(async move {
                        while chat_hub_width_rx.changed().await.is_ok() {
                            // The splitter reports its final width once per drag,
                            // so this writes one row instead of one per frame.
                            let value = *chat_hub_width_rx.borrow_and_update();
                            let Some(width) = value.filter(|_| !width_options.demo) else {
                                continue;
                            };
                            let _ = tokio::time::timeout(
                                Duration::from_secs(2),
                                native::data_command(
                                    &width_options,
                                    "set_config",
                                    json!({
                                        "key": crate::prefs::CHAT_HUB_WIDTH_KEY,
                                        "value": f64::from(width),
                                    }),
                                ),
                            )
                            .await;
                        }
                    });
                    let mut child_stopped = stopped.clone();
                    let child_follower = tokio::spawn(async move {
                        let mut task: Option<tokio::task::JoinHandle<()>> = None;
                        loop {
                            tokio::select! {
                                _ = child_stopped.changed() => break,
                                changed = child_target.changed() => {
                                    if changed.is_err() { break; }
                                }
                            }
                            if let Some(previous) = task.take() { previous.abort(); }
                            let target = child_target.borrow_and_update().clone();
                            if let Some((generation, epoch, id)) = target {
                                let options = child_options.clone();
                                let tx = child_tx.clone();
                                task = Some(tokio::spawn(async move {
                                    let (local_tx, mut updates) = mpsc::channel::<Update>(16);
                                    let relay = async {
                                        while let Some(update) = updates.recv().await {
                                            if !send(&tx, generation, UpdateKind::Child(epoch, id.clone(), Box::new(update.kind))).await { break; }
                                        }
                                    };
                                    tokio::select! {
                                        _ = follow(options, local_tx, generation, id.clone()) => {},
                                        _ = relay => {},
                                    }
                                }));
                            }
                        }
                        if let Some(previous) = task.take() { previous.abort(); }
                    });
                    tokio::select! {
                        _ = stopped.changed() => {},
                        _ = coordinate(options, rx, tx) => {},
                    }
                    let _ = stop_on_exit.send(true);
                    let _ = child_follower.await;
                    let _ = writer.await;
                    let _ = geometry_writer.await;
                    let _ = width_writer.await;
                });
                // Runtime drop cancels every selected-session and list task as well.
            })?;
        Ok(Self {
            commands,
            updates,
            sidebar_collapsed: Some(sidebar_collapsed),
            chat_hub_width: Some(chat_hub_width),
            geometry: Some(geometry),
            child,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.sidebar_collapsed.take();
        self.chat_hub_width.take();
        self.geometry.take();
        let _ = self.stop.send(true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

async fn send(tx: &mpsc::Sender<Update>, generation: u64, kind: UpdateKind) -> bool {
    let queued = Instant::now();
    let Ok(permit) = tx.reserve().await else {
        return false;
    };
    let queue_depth = tx.max_capacity() - tx.capacity();
    permit.send(Update {
        generation,
        queued,
        queue_depth,
        kind,
    });
    true
}

async fn coordinate(options: Options, mut rx: mpsc::Receiver<Command>, tx: mpsc::Sender<Update>) {
    let list_options = options.clone();
    let list_tx = tx.clone();
    let (watch_tx, watch_rx) = watch::channel(None::<String>);
    let (sessions_tx, sessions_rx) = watch::channel(Vec::<Session>::new());
    if !options.demo {
        tokio::spawn(watch_decisions(
            options.clone(),
            tx.clone(),
            watch_rx,
            sessions_rx,
        ));
    }
    tokio::spawn(async move {
        loop {
            if list_options.demo {
                if !send(
                    &list_tx,
                    0,
                    UpdateKind::Sessions(
                        (1..=3)
                            .map(|n| Session {
                                id: format!("demo-{n}"),
                                title: format!("{} {n}", rust_i18n::t!("demo")),
                                status: "executing".into(),
                                ..Session::default()
                            })
                            .collect(),
                    ),
                )
                .await
                {
                    return;
                }
            } else {
                match native::connect(&list_options).await {
                    Some(client) => {
                        let started = Instant::now();
                        let sessions = match client.get("/control/v1/workflows").await {
                            Ok(value) => {
                                serde_json::from_value::<Vec<Session>>(value).map_err(|_| "decode")
                            }
                            Err(_) => Err("request"),
                        };
                        match sessions {
                            Ok(sessions) => {
                                let _ = sessions_tx.send(sessions.clone());
                                if !send(&list_tx, 0, UpdateKind::Sessions(sessions)).await
                                    || !send(&list_tx, 0, UpdateKind::Connected(true)).await
                                {
                                    return;
                                }
                            }
                            Err(stage) => {
                                eprintln!(
                                    "chatspeed-gpui: session list refresh failed (stage={stage}, elapsed_ms={})",
                                    started.elapsed().as_millis(),
                                );
                                if !send(&list_tx, 0, UpdateKind::Connected(false)).await {
                                    return;
                                }
                            }
                        }
                        // Appearance is optional and must not delay publishing the list.
                        let fetched_at = Instant::now();
                        let config = tokio::time::timeout(
                            Duration::from_secs(5),
                            client.post(
                                &chatspeed_runtime_client::data_command_path("get_all_config"),
                                &json!({}),
                            ),
                        )
                        .await;
                        if let Ok(Ok(config)) = config {
                            let show_cost = config["show_today_cost_stats"].as_bool() == Some(true);
                            if !send(&list_tx, 0, UpdateKind::Config(config, fetched_at)).await {
                                return;
                            }
                            if show_cost {
                                let fetch = |command| {
                                    let path = chatspeed_runtime_client::data_command_path(command);
                                    let client = &client;
                                    async move { client.post(&path, &json!({})).await }
                                };
                                if let Ok((Ok(rows), Ok(providers))) =
                                    tokio::time::timeout(Duration::from_secs(5), async {
                                        tokio::join!(
                                            fetch("get_ccproxy_today_cost_stats"),
                                            fetch("get_all_ai_models")
                                        )
                                    })
                                    .await
                                {
                                    if !send(
                                        &list_tx,
                                        0,
                                        UpdateKind::TodayCost(native::today_cost(
                                            &rows, &providers,
                                        )),
                                    )
                                    .await
                                    {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    None => {
                        if !send(&list_tx, 0, UpdateKind::Connected(false)).await {
                            return;
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
    let mut selection: Option<tokio::task::JoinHandle<()>> = None;
    while let Some(command) = rx.recv().await {
        match command {
            Command::DesktopMenu(action) => {
                use chatspeed_runtime_client::{desktop_menu, try_discovery_path};
                let accepted = if options.demo {
                    false
                } else if let Ok(discovery) = try_discovery_path(options.discovery.as_deref()) {
                    let dir = discovery
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or_else(|| std::path::Path::new("."));
                    desktop_menu::request(dir, action).await.is_ok()
                } else {
                    false
                };
                if !accepted && !send(&tx, 0, UpdateKind::DesktopMenuUnavailable).await {
                    return;
                }
            }
            Command::SetSound { chime, muted } => {
                let saved = options.demo
                    || native::data_command(
                        &options,
                        "set_config",
                        json!({"key": chime.config_key(), "value": muted}),
                    )
                    .await
                    .is_ok();
                if !send(
                    &tx,
                    0,
                    UpdateKind::SoundSaved {
                        chime,
                        muted,
                        saved,
                    },
                )
                .await
                {
                    return;
                }
            }
            Command::Metrics(mut metrics, path) => {
                // Low-frequency proc sampling and append-only writes stay off the UI thread.
                let _ = tokio::task::spawn_blocking(move || {
                    if metrics.emit(path.as_deref()).is_err() {
                        eprintln!("{}", rust_i18n::t!("metrics_error"));
                    }
                })
                .await;
            }
            Command::Select { generation, id } => {
                if !id.starts_with("subagent_") && !id.starts_with("task_") {
                    let _ = watch_tx.send(Some(id.clone()));
                }
                if let Some(task) = selection.take() {
                    task.abort();
                }
                let options = options.clone();
                let tx = tx.clone();
                selection = Some(tokio::spawn(async move {
                    follow(options, tx, generation, id).await;
                }));
            }
            Command::SubmitQueuedMessage {
                generation,
                session,
                queue_id,
                signal,
            } => {
                let result = if options.demo {
                    Err(rust_i18n::t!("queued_message_send_failed").to_string())
                } else {
                    native::control_post(
                        &options,
                        &format!("/control/v1/workflows/{session}/signal"),
                        signal,
                    )
                    .await
                };
                if let Err(message) = result {
                    if !send(
                        &tx,
                        generation,
                        UpdateKind::QueueSubmissionFailed { queue_id, message },
                    )
                    .await
                    {
                        return;
                    }
                }
            }
            Command::ApprovalBatch { session, tool_ids } => {
                if options.demo {
                    continue;
                }
                let path = format!("/control/v1/workflows/{session}/signal");
                for id in tool_ids {
                    let signal =
                        json!({"type":"approval", "id":id, "approved":true, "approve_all":false});
                    if let Err(error) = native::control_post(&options, &path, signal).await {
                        if !send(&tx, 0, UpdateKind::Error(error)).await {
                            return;
                        }
                    }
                }
            }
            Command::RemoveQueuedMessage { generation, session, queue_id, requested } => {
                let path = format!("/control/v1/workflows/{session}/signal");
                let signal = json!({"type": "remove_queued_user_message", "queued_user_message_id": queue_id});
                if let Err(error) = native::control_post(&options, &path, signal).await {
                    eprintln!("queue removal unconfirmed ({session}/{queue_id}): {error}");
                    let message = rust_i18n::t!("queued_message_removal_unconfirmed").into_owned();
                    if !send(&tx, generation, UpdateKind::QueueRemovalUnconfirmed { queue_id, requested, message }).await {
                        return;
                    }
                }
            }
            Command::SubmitTurn { generation, session, client_id, signal } => {
                let path = format!("/control/v1/workflows/{session}/signal");
                if let Err(message) = native::control_post(&options, &path, signal).await {
                    if !send(&tx, generation, UpdateKind::TurnUnconfirmed { client_id, message }).await {
                        return;
                    }
                }
            }
            Command::Signal { id, signal } => {
                if options.demo {
                    continue;
                }
                let path = format!("/control/v1/workflows/{id}/signal");
                if let Err(error) = native::control_post(&options, &path, signal).await {
                    if !send(&tx, 0, UpdateKind::Error(error)).await {
                        return;
                    }
                }
            }
            // A stopped workflow answers only after compression finishes. Keep
            // selection, polling and other signals off this long request's lane.
            Command::ManualCompress { session, requested } => {
                let options = options.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    run_manual_compression(options, tx, session, requested).await;
                });
            }
            Command::Rewind {
                generation,
                session,
            } => {
                let result = native::workflow_command(
                    &options,
                    "delete_last_workflow_message",
                    json!({"session_id": session}),
                    Some(&idempotency_key("rewind")),
                )
                .await
                .and_then(decode_rewind_response);
                if !send(&tx, generation, UpdateKind::Rewound(result)).await {
                    return;
                }
            }
            Command::EditSession { session, title } => {
                let (command, payload) = match &title {
                    Some(title) => ("update_workflow_title", json!({"session_id": session, "title": title})),
                    None => ("delete_workflow", json!({"session_id": session})),
                };
                let result = native::workflow_command(
                    &options,
                    command,
                    payload,
                    Some(&idempotency_key(command)),
                ).await.map(|_| ());
                if !send(&tx, 0, UpdateKind::SessionEdited { session, title, result }).await {
                    return;
                }
            }
            Command::ReadEfficiency { session, reply } => {
                let options = options.clone();
                tokio::spawn(async move {
                    let result = native::workflow_command(&options, "get_workflow_efficiency_report", json!({"session_id": session}), None).await;
                    let _ = reply.send(result);
                });
            }
            Command::ListAutomations => {
                let result = native::control_get(&options, "/control/v1/automations")
                    .await
                    .and_then(|value| serde_json::from_value(value).map_err(|error| error.to_string()));
                if !send(&tx, 0, UpdateKind::Automations(result)).await {
                    return;
                }
            }
            Command::ListAutomationRuns(id) => {
                let path = format!("/control/v1/automations/{id}/runs");
                let result = native::control_get(&options, &path)
                    .await
                    .and_then(|value| serde_json::from_value(value).map_err(|error| error.to_string()));
                if !send(&tx, 0, UpdateKind::AutomationRuns(id, result)).await {
                    return;
                }
            }
            Command::ActOnAutomation { id, action } => {
                let (operation, payload) = automation_request(action);
                let path = format!("/control/v1/automations/{id}/{operation}");
                let result = match native::connect(&options).await {
                    Some(client) => client.post_with_idempotency(&path, &payload, &idempotency_key(operation)).await.map(|_| ()).map_err(|error| error.to_string()),
                    None => Err(rust_i18n::t!("automation_action_failed").to_string()),
                };
                let update = match result {
                    Ok(()) => UpdateKind::Automations(native::control_get(&options, "/control/v1/automations").await.and_then(|value| serde_json::from_value(value).map_err(|error| error.to_string()))),
                    Err(error) => UpdateKind::Error(error),
                };
                if !send(&tx, 0, update).await {
                    return;
                }
            }
            Command::AnalyzeImages { target, query, paths, mut reply } => {
                let options = options.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        _ = reply.closed() => {},
                        result = analyze_images(options, target, query, paths) => { let _ = reply.send(result); }
                    }
                });
            }
            Command::ListChatHubs(reply) => {
                let options = options.clone();
                tokio::spawn(async move {
                    let result = native::data_command(&options, "get_all_chat_hubs", json!({})).await;
                    let _ = reply.send(result);
                });
            }
            Command::ReadAutomation { id, reply } => {
                let result = native::control_get(&options, &format!("/control/v1/automations/{id}")).await;
                let _ = reply.send(result);
            }
            Command::DraftAutomation { id, body, reply } => {
                let input = json!({"automation_id": id, "spec": body["spec"], "intent": null});
                let result = native::control_post(&options, "/control/v1/automation-draft", input).await.and_then(|plan| {
                    if plan["base_revision"] != body["expected_revision"] {
                        return Err(rust_i18n::t!("automation_action_failed").to_string());
                    }
                    Ok(plan)
                });
                let _ = reply.send(result);
            }
            Command::ApplyAutomation(body) => {
                let path = "/control/v1/automation-apply";
                let result = match native::connect(&options).await {
                    Some(client) => client.post_with_idempotency(&path, &body, &idempotency_key("update-automation")).await.map(|_| ()).map_err(|error| error.to_string()),
                    None => Err(rust_i18n::t!("automation_action_failed").to_string()),
                };
                let update = match result {
                    Ok(()) => UpdateKind::Automations(native::control_get(&options, "/control/v1/automations").await.and_then(|value| serde_json::from_value(value).map_err(|error| error.to_string()))),
                    Err(error) => UpdateKind::Error(error),
                };
                if !send(&tx, 0, update).await { return; }
            }
            Command::CreateAutomation(spec) => {
                let result = match native::connect(&options).await {
                    Some(client) => client
                        .post_with_idempotency(
                            "/control/v1/automations",
                            &spec,
                            &idempotency_key("create-automation"),
                        )
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string()),
                    None => Err(rust_i18n::t!("automation_create_failed").to_string()),
                };
                if !send(&tx, 0, UpdateKind::AutomationCreated(result)).await {
                    return;
                }
            }
            Command::Stop { id } => {
                if options.demo {
                    continue;
                }
                let path = format!("/control/v1/workflows/{id}/stop");
                if let Err(error) = native::control_post(&options, &path, json!({})).await {
                    if !send(&tx, 0, UpdateKind::Error(error)).await {
                        return;
                    }
                }
            }
            Command::Resume { session, agent_id, reply } => {
                let options = options.clone();
                tokio::spawn(async move {
                    let result = resume_workflow(&options, &session, agent_id).await;
                    let _ = reply.send(result);
                });
            }
            Command::CreateWorkflow {
                agent_id,
                allowed_paths,
                final_audit,
                inherited_agent_config,
                unlimited_retry,
            } => {
                if options.demo {
                    continue;
                }
                let options = options.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let result = create_workflow(
                        &options,
                        agent_id,
                        allowed_paths,
                        final_audit,
                        inherited_agent_config,
                    )
                    .await;
                    let result = match result {
                        Ok(id) if unlimited_retry => set_unlimited_retry(&options, &id, true)
                            .await.map(|_| id),
                        result => result,
                    };
                    let _ = send(&tx, 0, UpdateKind::WorkflowCreated(result)).await;
                });
            }
            Command::StartNew {
                agent_id,
                prompt,
                attached_context,
                metadata,
                allowed_paths,
                planning_mode,
                final_audit,
                unlimited_retry,
            } => {
                if options.demo {
                    if !send(
                        &tx,
                        0,
                        UpdateKind::StartFailed("demo mode cannot start a session".into()),
                    )
                    .await
                    {
                        return;
                    }
                    continue;
                }
                match start_session(&options, agent_id, &prompt, attached_context, metadata, allowed_paths, planning_mode, final_audit, unlimited_retry).await {
                    Ok(id) => {
                        if !send(&tx, 0, UpdateKind::Opened(id)).await {
                            return;
                        }
                    }
                    Err(error) => {
                        if !send(&tx, 0, UpdateKind::StartFailed(error)).await {
                            return;
                        }
                    }
                }
            }
            Command::SetAllowedPaths { session, paths } => {
                let result = native::workflow_command(
                    &options,
                    "update_workflow_allowed_paths",
                    json!({"session_id": session, "allowed_paths": paths}),
                    Some(&idempotency_key("allowed-paths")),
                )
                .await
                .map(|_| json!({"allowedPaths": paths}));
                if !send(&tx, 0, UpdateKind::ConfigSaved { session, key: "allowed-paths", result }).await {
                    return;
                }
            }
            Command::ListDir { generation, path } => {
                let tx = tx.clone();
                tokio::task::spawn(async move {
                    let listing = tokio::task::spawn_blocking({
                        let path = path.clone();
                        move || crate::native::list_dir(&path)
                    })
                    .await;
                    let (entries, error) = match listing {
                        Ok(Ok(entries)) => (entries, None),
                        Ok(Err(error)) => (Vec::new(), Some(error)),
                        Err(error) => (Vec::new(), Some(error.to_string())),
                    };
                    let _ = send(
                        &tx,
                        generation,
                        UpdateKind::Dir {
                            path,
                            entries,
                            error,
                        },
                    )
                    .await;
                });
            }
            Command::Catalogue => {
                if options.demo {
                    continue;
                }
                // Never let a slow catalogue endpoint delay Select/StartNew;
                // the command loop must stay responsive.
                let options = options.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let agents = native::control_get(&options, "/control/v1/agents")
                        .await
                        .ok()
                        .and_then(|value| value.as_array().cloned())
                        .unwrap_or_default();
                    let models = native::data_command(&options, "get_all_ai_models", json!({}))
                        .await
                        .ok()
                        .and_then(|value| value.as_array().cloned())
                        .unwrap_or_default();
                    let schemes = native::data_command(&options, "get_sandbox_schemes", json!({}))
                        .await
                        .ok()
                        .and_then(|value| value.as_array().cloned())
                        .unwrap_or_default();
                    let skills =
                        native::workflow_command(&options, "get_system_skills", json!({}), None)
                            .await
                            .ok()
                            .and_then(|value| value.as_array().cloned())
                            .unwrap_or_default();
                    // The task ends here, so a closed channel needs no branch.
                    let _ = send(
                        &tx,
                        0,
                        UpdateKind::Catalogue {
                            agents,
                            models,
                            skills,
                            schemes,
                        },
                    )
                    .await;
                });
            }
            Command::Tools => {
                if options.demo {
                    continue;
                }
                let options = options.clone();
                let tx = tx.clone();
                tokio::spawn(async move { fetch_tools(options, tx).await });
            }
            Command::SetAgent { session, agent } => {
                if options.demo {
                    continue;
                }
                let command = "update_workflow_agent_id";
                let params = json!({"session_id": session, "agent_id": agent});
                let result = native::workflow_command(
                    &options,
                    command,
                    params,
                    Some(&idempotency_key(command)),
                )
                .await;
                let result = result.and_then(|reply| {
                    if let Some(text) = reply["agent_config"].as_str() {
                        serde_json::from_str::<Value>(text).map_err(|error| error.to_string())
                    } else {
                        Ok(reply["agent_config"].clone())
                    }
                }).map(|config| json!({"agent_id": agent, "agent_config": config}));
                if !send(&tx, 0, UpdateKind::ConfigSaved { session, key: "agent", result }).await {
                    return;
                }
            }
            Command::SetModelConfig { generation, session, configs } => {
                if options.demo {
                    continue;
                }
                let command = "update_workflow_model_config";
                let params = json!({"session_id": session, "configs": configs});
                let result = native::workflow_command(&options, command, params, Some(&idempotency_key(command))).await;
                if !send(&tx, generation, UpdateKind::ModelsSaved(result.map(|_| configs))).await { return; }
            }
            Command::SetSandbox {
                session,
                mode,
                scheme,
            } => {
                if options.demo {
                    continue;
                }
                let command = "update_workflow_sandbox_config";
                let params = json!({
                    "session_id": session,
                    "execution_mode": mode,
                    "sandbox_scheme_id": scheme,
                });
                let result = native::workflow_command(
                    &options,
                    command,
                    params,
                    Some(&idempotency_key(command)),
                )
                .await;
                let result = result.map(|_| json!({"sandboxOverride": true, "sandboxExecutionMode": mode, "sandboxSchemeId": scheme}));
                if !send(&tx, 0, UpdateKind::ConfigSaved { session, key: "sandbox", result }).await {
                    return;
                }
            }
            Command::ClearContext { generation, session } => {
                if options.demo { continue; }
                let command = "workflow_begin_new_context_frame";
                let result = native::workflow_command(&options, command, json!({"session_id":session}), Some(&idempotency_key(command))).await;
                if !send(&tx, generation, UpdateKind::ContextCleared(result)).await { return; }
            }
            Command::SetAutoCompress { session, enabled } => {
                if options.demo {
                    continue;
                }
                let result = native::workflow_command(
                    &options,
                    "update_workflow_auto_compress",
                    json!({"session_id": session, "auto_compress": enabled}),
                    Some(&idempotency_key("auto-compress")),
                )
                .await;
                if !send(
                    &tx,
                    0,
                    UpdateKind::SettingsChanged {
                        session,
                        key: "autoCompress",
                        result: result.map(|_| ()),
                    },
                )
                .await
                {
                    return;
                }
            }
            Command::SetUnlimitedRetry { session, enabled } => {
                if options.demo {
                    continue;
                }
                let options = options.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let result = set_unlimited_retry(&options, &session, enabled).await;
                    let _ = send(&tx, 0, UpdateKind::SettingsChanged {
                        session,
                        key: "unlimited_retry",
                        result: result.map(|_| ()),
                    }).await;
                });
            }
            Command::SetFinalAudit { session, enabled } => {
                if options.demo {
                    continue;
                }
                let result = native::workflow_command(
                    &options,
                    "update_workflow_final_audit",
                    json!({"session_id": session, "final_audit": enabled}),
                    Some(&idempotency_key("final-audit")),
                )
                .await;
                if !send(
                    &tx,
                    0,
                    UpdateKind::SettingsChanged {
                        session,
                        key: "finalAudit",
                        result: result.map(|_| ()),
                    },
                )
                .await
                {
                    return;
                }
            }
            Command::SetApprovalLevel { session, level } => {
                if options.demo {
                    continue;
                }
                let result = native::workflow_command(
                    &options,
                    "update_workflow_approval_level",
                    json!({"session_id": session, "approval_level": level}),
                    Some(&idempotency_key("approval-level")),
                )
                .await;
                let result = result.map(|_| json!({"approvalLevel": level}));
                if !send(&tx, 0, UpdateKind::ConfigSaved { session, key: "approval", result }).await {
                    return;
                }
            }
            Command::SetPlanning { session, enabled } => {
                if options.demo {
                    continue;
                }
                let result = native::workflow_command(
                    &options,
                    "update_workflow_phase",
                    json!({
                        "session_id": session,
                        "phase": if enabled { "planning" } else { "standard" },
                    }),
                    Some(&idempotency_key("workflow-phase")),
                )
                .await;
                if !send(
                    &tx,
                    0,
                    UpdateKind::SettingsChanged {
                        session,
                        key: "phase",
                        result: result.map(|_| ()),
                    },
                )
                .await
                {
                    return;
                }
            }
            Command::SetPersonality {
                session,
                personality,
            } => {
                if options.demo {
                    continue;
                }
                let result = native::workflow_command(
                    &options,
                    "update_workflow_personality",
                    json!({"session_id": session, "personality": personality}),
                    Some(&idempotency_key("personality")),
                )
                .await;
                if let Err(error) = result {
                    if !send(&tx, 0, UpdateKind::Error(error)).await {
                        return;
                    }
                }
            }
            Command::SetSkills {
                session,
                enabled,
                selected,
            } => {
                if options.demo {
                    continue;
                }
                let result = native::workflow_command(
                    &options,
                    "update_workflow_skills_config",
                    json!({
                        "session_id": session,
                        "skill_enabled": enabled,
                        "selected_skills": selected,
                    }),
                    Some(&idempotency_key("skills-config")),
                )
                .await;
                let result = result.map(|_| json!({"skillEnabled": enabled, "selectedSkills": selected}));
                if !send(&tx, 0, UpdateKind::ConfigSaved { session, key: "skills", result }).await {
                    return;
                }
            }
            Command::SetShellRules { session, config } => {
                if options.demo {
                    continue;
                }
                let result = native::workflow_command(
                    &options,
                    "update_workflow_agent_config",
                    json!({
                        "session_id": session,
                        "agent_config": config.to_string(),
                    }),
                    Some(&idempotency_key("shell-rules")),
                )
                .await
                .map(|_| json!({"shellPolicy": config["shellPolicy"]}));
                if !send(&tx, 0, UpdateKind::ConfigSaved { session, key: "shell-rules", result }).await {
                    return;
                }
            }
            Command::SetAgentConfig { session, config } => {
                if options.demo {
                    continue;
                }
                let result = native::workflow_command(
                    &options,
                    "update_workflow_agent_config",
                    json!({
                        "session_id": session,
                        "agent_config": serde_json::to_string(&config).unwrap_or_default(),
                    }),
                    Some(&idempotency_key("agent-config")),
                )
                .await;
                if let Err(error) = result {
                    if !send(&tx, 0, UpdateKind::Error(error)).await {
                        return;
                    }
                }
            }
            Command::SearchFiles {
                request,
                paths,
                query,
            } => {
                if options.demo {
                    continue;
                }
                let files = native::workflow_command(
                    &options,
                    "search_workspace_files",
                    json!({"paths": paths, "query": query}),
                    None,
                )
                .await
                .ok()
                .and_then(|value| value.as_array().cloned())
                .unwrap_or_default();
                if !send(&tx, 0, UpdateKind::Files { request, files }).await {
                    return;
                }
            }
            Command::Older {
                generation,
                id,
                before,
            } => {
                if options.demo {
                    if !send(
                        &tx,
                        generation,
                        UpdateKind::Older(Model::demo_history(&id, before.parse().unwrap_or(1))),
                    )
                    .await
                    {
                        return;
                    }
                    continue;
                }
                // This query cannot mutate runtime state. The compatibility route retains camelCase rows.
                if let Some(client) = native::connect(&options).await {
                    if let Ok(value) = client
                        .post(
                            "/control/v1/workflow-commands/get_earlier_workflow_message_page",
                            &json!({"session_id":id,"before_message_id":before,"limit":PAGE_LIMIT}),
                        )
                        .await
                    {
                        if let Ok(page) = serde_json::from_value(value) {
                            if !send(&tx, generation, UpdateKind::Older(page)).await {
                                return;
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(task) = selection {
        task.abort();
    }
}

/// Fetches the tool catalogue without holding up workflow commands.
///
/// `get_available_tools` may wait on MCP discovery, so it gets its own bounded
/// request and never runs on the command loop.
async fn fetch_tools(options: Options, tx: mpsc::Sender<Update>) {
    let tools = tokio::time::timeout(
        Duration::from_secs(8),
        native::data_command(&options, "get_available_tools", json!({})),
    )
    .await
    .ok()
    .and_then(|result| result.ok())
    .and_then(|value| value.as_array().cloned())
    .unwrap_or_default();
    let _ = send(&tx, 0, UpdateKind::Tools(tools)).await;
}

async fn analyze_images(options: Options, mut target: Value, query: String, paths: Vec<std::path::PathBuf>) -> Option<String> {
    use base64::Engine as _;
    use std::io::Read as _;
    if paths.is_empty() || paths.len() > 4 { return None; }
    let images = tokio::task::spawn_blocking(move || {
        let mut remaining = 8 * 1024 * 1024;
        let mut images = Vec::new();
        for path in paths {
            let mut bytes = Vec::new();
            let limit = remaining.min(4 * 1024 * 1024);
            if !std::fs::metadata(&path).ok()?.is_file() { return None; }
            let file = std::fs::File::open(path).ok()?;
            if !file.metadata().ok()?.is_file() { return None; }
            file.take((limit + 1) as u64).read_to_end(&mut bytes).ok()?;
            if bytes.len() > limit { return None; }
            remaining -= bytes.len();
            let mime = match image::guess_format(&bytes).ok()? {
                image::ImageFormat::Png => "image/png",
                image::ImageFormat::Jpeg => "image/jpeg",
                image::ImageFormat::WebP => "image/webp",
                _ => return None,
            };
            let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
            images.push(format!("data:{mime};base64,{encoded}"));
        }
        Some(images)
    }).await.ok()??;
    target["query"] = query.into();
    target["images"] = json!(images);
    let discovery = chatspeed_runtime_client::load_discovery(options.discovery.as_deref()).ok()?;
    let client = chatspeed_runtime_client::RuntimeClient::with_timeout(&discovery, Duration::from_secs(65)).ok()?;
    let result: Value = client.post_json("/control/v1/workflows/vision", &target).await.ok()?;
    result["description"].as_str().filter(|s| !s.trim().is_empty()).map(str::to_owned)
}

fn idempotency_key(command: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("gpui-{command}-{nanos}")
}

/// Creates a workflow session on the primary agent and starts it with `prompt`.
///
/// Matches the Vue new-workflow flow: create carries the query the list shows,
/// start carries the first prompt the engine runs.
/// Creates an empty workflow and returns its session id. The prompt is sent by
/// the composer afterwards, so nothing is started here.
async fn create_workflow(
    options: &Options,
    agent_id: Option<String>,
    allowed_paths: Option<Value>,
    final_audit: Option<bool>,
    inherited_agent_config: Option<String>,
) -> Result<String, String> {
    let client = native::connect(options)
        .await
        .ok_or_else(|| "runtime unavailable".to_string())?;
    let agent_id = match agent_id {
        Some(id) => id,
        None => fetch_default_agent_id(&client).await?,
    };
    let created = client
        .post(
            "/control/v1/workflows",
            &json!({
                "user_query": "",
                "agent_id": agent_id,
                "allowed_paths": allowed_paths,
                "auto_approve_plan": null,
                "final_audit": final_audit,
                "inherited_agent_config": inherited_agent_config,
            }),
        )
        .await
        .map_err(|error| error.to_string())?;
    created["session_id"]
        .as_str()
        .ok_or_else(|| "runtime returned no session id".to_string())
        .map(str::to_owned)
}

fn resume_start_request(session: &str, agent_id: String) -> WorkflowStartRequest {
    WorkflowStartRequest {
        session_id: session.to_owned(),
        agent_id,
        initial_prompt: None,
        initial_metadata: None,
        initial_attached_context: None,
        planning_mode: None,
    }
}

fn is_live_start_conflict(error: &ClientError) -> bool {
    matches!(error, ClientError::Server(response)
        if response.status == 409
            && response.presentation.as_ref().and_then(|p| p.reason)
                == Some(ErrorReason::SessionAlreadyExists))
}

async fn resume_workflow(options: &Options, session: &str, agent_id: Option<String>) -> Result<(), String> {
    let client = native::connect(options)
        .await
        .ok_or_else(|| rust_i18n::t!("resume_runtime_unavailable").to_string())?;
    let path = format!("/control/v1/workflows/{session}");
    // The selected workflow already has an authoritative snapshot in the UI.
    // Only fetch another one if that snapshot has not arrived yet.
    let agent_id = match agent_id {
        Some(agent_id) => agent_id,
        None => client
            .get(&format!("{path}?limit=1"))
            .await
            .map_err(|error| user_error_message(&error).to_owned())?["workflow"]["agent_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| rust_i18n::t!("resume_agent_missing").to_string())?,
    };
    let body = serde_json::to_value(resume_start_request(session, agent_id))
        .map_err(|error| error.to_string())?;
    match client.post(&format!("{path}/start"), &body).await {
        Ok(_) => Ok(()),
        // Only an existing live executor can receive the continue signal.
        Err(error) if is_live_start_conflict(&error) => client
            .post(&format!("{path}/signal"), &json!({"type": "continue"}))
            .await
            .map(|_| ())
            .map_err(|error| user_error_message(&error).to_owned()),
        Err(error) => Err(user_error_message(&error).to_owned()),
    }
}

#[test]
fn resume_request_uses_the_saved_agent_without_replaying_the_prompt() {
    let request = resume_start_request("session-1", "saved-agent".to_owned());
    assert_eq!(
        serde_json::to_value(request).expect("serialize resume request"),
        json!({
            "session_id": "session-1",
            "agent_id": "saved-agent",
            "initial_prompt": null,
            "initial_metadata": null,
            "initial_attached_context": null,
            "planning_mode": null,
        })
    );
}

#[test]
fn resume_signals_only_a_live_executor_conflict() {
    let conflict = |reason| {
        ClientError::Server(chatspeed_runtime_client::ClientResponseError {
            legacy_display: String::new(),
            status: 409,
            code: "conflict".to_owned(),
            message: String::new(),
            presentation: Some(chatspeed_contracts::UserErrorPresentation {
                schema_version: 1,
                message: String::new(),
                reason,
                upstream_status: None,
            }),
        })
    };
    assert!(is_live_start_conflict(&conflict(Some(ErrorReason::SessionAlreadyExists))));
    assert!(!is_live_start_conflict(&conflict(Some(ErrorReason::SessionStopping))));
    assert!(!is_live_start_conflict(&conflict(None)));
}

async fn fetch_default_agent_id(client: &RuntimeClient) -> Result<String, String> {
    let agents = client
        .get("/control/v1/agents")
        .await
        .map_err(|error| error.to_string())?;
    agents.as_array()
        .and_then(|agents| default_workflow_agent(agents))
        .and_then(|agent| agent["id"].as_str())
        .map(str::to_owned)
        .ok_or_else(|| rust_i18n::t!("agent_placeholder").to_string())
}

async fn set_unlimited_retry(options: &Options, session: &str, enabled: bool) -> Result<(), String> {
    native::workflow_command(
        options,
        "update_workflow_unlimited_retry",
        json!({"session_id": session, "unlimited_retry": enabled}),
        Some(&idempotency_key("unlimited-retry")),
    )
    .await
    .map(|_| ())
}

async fn start_session(
    options: &Options,
    agent_id: Option<String>,
    prompt: &str,
    attached_context: Option<String>,
    metadata: Option<Value>,
    allowed_paths: Option<Vec<String>>,
    planning_mode: bool,
    final_audit: Option<bool>,
    unlimited_retry: bool,
) -> Result<String, String> {
    let client = native::connect(options)
        .await
        .ok_or_else(|| "runtime unavailable".to_string())?;
    let agent_id = match agent_id {
        Some(id) => id,
        None => fetch_default_agent_id(&client).await?,
    };
    let created = client
        .post(
            "/control/v1/workflows",
            &json!({
                "user_query": prompt,
                "agent_id": agent_id,
                "allowed_paths": allowed_paths,
                "auto_approve_plan": null,
                "final_audit": final_audit,
                "inherited_agent_config": null,
            }),
        )
        .await
        .map_err(|error| error.to_string())?;
    let session_id = created["session_id"]
        .as_str()
        .ok_or_else(|| "runtime returned no session id".to_string())?
        .to_owned();
    if unlimited_retry {
        set_unlimited_retry(options, &session_id, true).await?;
    }
    client
        .post(
            &format!("/control/v1/workflows/{session_id}/start"),
            &json!({
                "session_id": session_id,
                "agent_id": agent_id,
                "initial_prompt": prompt,
                "initial_metadata": metadata,
                "initial_attached_context": attached_context,
                "planning_mode": planning_mode.then_some(true),
            }),
        )
        .await
        .map_err(|error| error.to_string())?;
    Ok(session_id)
}

/// Keep notification subscriptions alive when the transcript switches sessions.
async fn watch_decisions(
    options: Options,
    tx: mpsc::Sender<Update>,
    mut selected: watch::Receiver<Option<String>>,
    mut sessions: watch::Receiver<Vec<Session>>,
) {
    let mut tasks = BTreeMap::<String, tokio::task::JoinHandle<()>>::new();
    let mut known = BTreeSet::new();
    loop {
        let active = selected.borrow_and_update().clone();
        let list = sessions.borrow_and_update().clone();
        let listed = list
            .iter()
            .map(|session| session.id.clone())
            .collect::<BTreeSet<_>>();
        // A newly opened workflow may be selected before its first list refresh.
        let mut wanted = list
            .iter()
            .filter(|session| !chimes::terminal(&session.status))
            .map(|session| session.id.clone())
            .collect::<BTreeSet<_>>();
        if let Some(id) = active {
            if listed.contains(&id) || !known.contains(&id) {
                wanted.insert(id);
            }
        }
        // Keep the last known IDs until a deleted selected workflow is replaced.
        known.retain(|id| listed.contains(id) || selected.borrow().as_ref() == Some(id));
        known.extend(listed);
        let removed = tasks
            .keys()
            .filter(|id| !wanted.contains(*id))
            .cloned()
            .collect::<Vec<_>>();
        for id in removed {
            if let Some(task) = tasks.remove(&id) {
                task.abort();
                let _ = task.await;
            }
            if !send(
                &tx,
                0,
                UpdateKind::Decisions {
                    owner: id,
                    pending: Vec::new(),
                    reminder: None,
                },
            )
            .await
            {
                return;
            }
        }
        for id in wanted {
            tasks
                .entry(id.clone())
                .or_insert_with(|| tokio::spawn(follow_decisions(options.clone(), tx.clone(), id)));
        }
        tokio::select! {
            result = selected.changed() => if result.is_err() { return; },
            result = sessions.changed() => if result.is_err() { return; },
        }
    }
}

async fn follow_decisions(options: Options, tx: mpsc::Sender<Update>, id: String) {
    let mut cursor: Option<String> = None;
    let mut state = NotificationState::default();
    let mut published = Vec::new();
    let mut reminder_pending = false;
    let mut message_cursor: Option<i64> = None;
    loop {
        if let Some(client) = native::connect(&options).await {
            match client.stream_workflow(&id, cursor.as_deref()).await {
                Ok(mut stream) => {
                    // Subscribe before hydration. Process buffered events after the snapshot,
                    // never replace state with a snapshot after processing newer live events.
                    if cursor.is_none() {
                        if let Ok(snapshot) =
                            client.get(&format!("/control/v1/workflows/{id}")).await
                        {
                            message_cursor = snapshot["messages"].as_array().and_then(|messages| {
                                messages.iter().filter_map(|message| message["id"].as_i64()).max()
                            });
                            let reminder = state.snapshot(&id, &snapshot);
                            let pending = state.pending();
                            if pending != published || reminder.is_some() {
                                published = pending.clone();
                                if !send(
                                    &tx,
                                    0,
                                    UpdateKind::Decisions {
                                        owner: id.clone(),
                                        pending,
                                        reminder,
                                    },
                                )
                                .await
                                {
                                    return;
                                }
                            }
                        }
                    }
                    loop {
                        match stream.next_event().await {
                            Ok(Some(event)) => {
                                if cursor
                                    .as_deref()
                                    .and_then(|value| value.rsplit_once(':'))
                                    .is_some_and(|(instance, sequence)| {
                                        instance == event.server_instance_id
                                            && sequence
                                                .parse::<u64>()
                                                .is_ok_and(|last| event.sequence <= last)
                                    })
                                {
                                    continue;
                                }
                                cursor =
                                    Some(chatspeed_runtime_client::stream_envelope_cursor(&event));
                                // Keep lightweight footer feedback alive without forwarding background transcripts.
                                if let Some(compression) = ManualCompressionEvent::from_payload(&event.payload) {
                                    if !send(&tx, 0, UpdateKind::CompressionEvent {
                                        session: id.clone(), instance: event.server_instance_id.clone(),
                                        sequence: event.sequence, event: compression,
                                    }).await {
                                        return;
                                    }
                                }
                                if event.payload["type"] == "message" {
                                    let id = event.payload["message_id"].as_str().and_then(|id| id.parse().ok());
                                    message_cursor = message_cursor.max(id);
                                }
                                if let Some(reminder) = WorkflowReminder::from_payload(&event.payload) {
                                    let publish = match &reminder {
                                        WorkflowReminder::Retry { .. }
                                        | WorkflowReminder::RetryCooldown { .. }
                                        | WorkflowReminder::Notification { .. } => {
                                            reminder_pending = true;
                                            true
                                        }
                                        WorkflowReminder::Activity => std::mem::take(&mut reminder_pending),
                                        WorkflowReminder::EndRetry => reminder_pending,
                                    };
                                    if publish && !send(&tx, 0, UpdateKind::WorkflowReminder {
                                        session: id.clone(), through: message_cursor, event: reminder,
                                    }).await {
                                        return;
                                    }
                                }
                                if !NotificationState::handles(&event.payload) {
                                    continue;
                                }
                                let reminder = state.event(&id, &event.payload);
                                let pending = state.pending();
                                if pending != published || reminder.is_some() {
                                    published = pending.clone();
                                    if !send(
                                        &tx,
                                        0,
                                        UpdateKind::Decisions {
                                            owner: id.clone(),
                                            pending,
                                            reminder,
                                        },
                                    )
                                    .await
                                    {
                                        return;
                                    }
                                }
                            }
                            Ok(None) => break,
                            Err(error) => {
                                if matches!(
                                    error,
                                    chatspeed_runtime_client::ClientError::Serialization(_)
                                ) {
                                    cursor = None;
                                }
                                break;
                            }
                        }
                    }
                }
                Err(_) => cursor = None,
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Subscribe before sending the signal so changing the selected transcript
/// cannot hide the result of a request that is still running.
async fn run_manual_compression(
    options: Options,
    tx: mpsc::Sender<Update>,
    session: String,
    requested: Instant,
) {
    use ManualCompressionEvent::{Applied, Running, Stopped, Unavailable};
    if options.demo {
        let _ = send(&tx, 0, UpdateKind::ManualCompressionResponse {
            session, requested, result: Err(ManualCompressionError::NotSent),
        }).await;
        return;
    }
    let Some(client) = native::connect(&options).await else {
        let _ = send(&tx, 0, UpdateKind::ManualCompressionResponse {
            session, requested, result: Err(ManualCompressionError::NotSent),
        }).await;
        return;
    };
    let stream = tokio::time::timeout(Duration::from_secs(2), client.stream_workflow(&session, None))
        .await.ok().and_then(Result::ok);
    let key = idempotency_key("manual-compress");
    let request = async {
        let result = native::manual_compress(&client, &session, &key).await;
        let unconfirmed = matches!(result, Ok(()) | Err(ManualCompressionError::Unconfirmed));
        let _ = send(&tx, 0, UpdateKind::ManualCompressionResponse {
            session: session.clone(), requested, result,
        }).await;
        unconfirmed
    };
    let Some(mut stream) = stream else {
        request.await;
        return;
    };
    let watch = async {
        let mut running = false;
        while let Ok(Some(envelope)) = stream.next_event().await {
            let Some(event) = ManualCompressionEvent::from_payload(&envelope.payload) else { continue; };
            if event == Stopped && !running {
                continue;
            }
            running |= event == Running;
            if !send(&tx, 0, UpdateKind::CompressionEvent {
                session: session.clone(),
                instance: envelope.server_instance_id,
                sequence: envelope.sequence,
                event,
            }).await || matches!(event, Applied | Unavailable | Stopped) {
                return;
            }
        }
    };
    tokio::pin!(watch, request);
    tokio::select! {
        _ = &mut watch => { request.await; }
        unconfirmed = &mut request => {
            if unconfirmed {
                // A live executor may accept a signal before it reaches the
                // compression boundary. Do not make that wait unbounded.
                let _ = tokio::time::timeout(Duration::from_secs(300), watch).await;
            }
        }
    }
}

/// SQLite audit records use UTC `YYYY-MM-DD HH:MM:SS`. Convert the
/// reported age once so subsequent UI ticks use a monotonic clock.
fn audit_started_at(value: &Value, now: std::time::SystemTime, tick: Instant) -> Option<Instant> {
    let text = value.as_str()?;
    let (date, time) = text.split_once(' ')?;
    let mut date = date.split('-');
    let mut time = time.split(':');
    let year: i64 = date.next()?.parse().ok()?;
    let month: i64 = date.next()?.parse().ok()?;
    let day: i64 = date.next()?.parse().ok()?;
    let hour: i64 = time.next()?.parse().ok()?;
    let minute: i64 = time.next()?.parse().ok()?;
    let second: i64 = time.next()?.parse().ok()?;
    if date.next().is_some() || time.next().is_some()
        || !(1970..=9999).contains(&year) || !(1..=12).contains(&month)
        || !(0..24).contains(&hour) || !(0..60).contains(&minute) || !(0..60).contains(&second)
    {
        return None;
    }
    let leap = |year| year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let months = [31, if leap(year) { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let month = (month - 1) as usize;
    if !(1..=months[month]).contains(&day) {
        return None;
    }
    let leap_days_through = |year| year / 4 - year / 100 + year / 400;
    let days = (year - 1970) * 365 + leap_days_through(year - 1) - leap_days_through(1969)
        + months[..month].iter().sum::<i64>() + day - 1;
    let seconds = days * 86400 + hour * 3600 + minute * 60 + second;
    let reported = std::time::UNIX_EPOCH.checked_add(Duration::from_secs(seconds as u64))?;
    tick.checked_sub(now.duration_since(reported).ok()?)
}

fn fold_running_tools(active: &mut BTreeMap<String, (i64, Value, Value)>, rows: &[Value]) {
    for row in rows {
        let kind = row["event_type"].as_str().unwrap_or_default();
        if matches!(kind, "workflow_started" | "workflow_completed" | "workflow_failed" | "workflow_cancelled") {
            active.clear();
        }
        let data = &row["event_data"];
        let Some(id) = data["tool_call_id"].as_str().filter(|id| !id.is_empty()) else { continue; };
        match kind {
            "tool_started" => {
                let Some(mut tool) = data.as_object().cloned() else { continue; };
                tool.insert("type".into(), json!("tool_started"));
                active.insert(id.to_owned(), (row["id"].as_i64().unwrap_or_default(), Value::Object(tool), row["created_at"].clone()));
            }
            "tool_completed" | "tool_failed" => { active.remove(id); }
            _ => {}
        }
    }
}

#[cfg(test)]
#[test]
fn audit_tool_restore_matches_call_ids_and_preserves_the_utc_start() {
    let mut active = BTreeMap::new();
    fold_running_tools(&mut active, &[
        json!({"id": 1, "event_type": "tool_started", "event_data": {"tool_call_id": "previous"}}),
        json!({"id": 2, "event_type": "workflow_started"}),
        json!({"id": 3, "event_type": "tool_started", "event_data": {"tool_call_id": "done"}}),
        json!({"id": 4, "event_type": "tool_started", "event_data": {"tool_call_id": "active", "tool_name": "bash"}, "created_at": "2024-02-29 23:59:50"}),
    ]);
    fold_running_tools(&mut active, &[
        json!({"id": 5, "event_type": "tool_failed", "event_data": {"tool_call_id": "done"}}),
    ]);
    assert_eq!(active.len(), 1);
    let (_, tool, at) = &active["active"];
    assert_eq!(tool["type"], "tool_started");
    assert_eq!(tool["tool_name"], "bash");
    let wall_now = std::time::UNIX_EPOCH + Duration::from_secs(1_709_251_202);
    let tick = Instant::now();
    assert_eq!(audit_started_at(at, wall_now, tick), tick.checked_sub(Duration::from_secs(12)));
    assert_eq!(audit_started_at(&Value::Null, wall_now, tick), None);
    assert_eq!(audit_started_at(&json!("2023-02-29 23:59:50"), wall_now, tick), None);
}

async fn running_tools(client: &RuntimeClient, id: &str) -> Option<Vec<(Value, Option<Instant>)>> {
    let limit = chatspeed_contracts::workflow::WORKFLOW_EVENTS_MAX_LIMIT;
    let mut active = BTreeMap::new();
    let mut after = 0;
    for _ in 0..20 {
        let page = client.get(&format!("/control/v1/workflows/{id}/events?after={after}&limit={limit}")).await.ok()?;
        let rows = page.as_array()?;
        fold_running_tools(&mut active, rows);
        if rows.len() < limit as usize {
            let mut active: Vec<_> = active.into_values().collect();
            active.sort_unstable_by_key(|(id, _, _)| *id);
            let now = std::time::SystemTime::now();
            let tick = Instant::now();
            return Some(active.into_iter().map(|(_, tool, at)| (tool, audit_started_at(&at, now, tick))).collect());
        }
        after = rows.last()?.get("id")?.as_i64().filter(|next| *next > after)?;
    }
    // A truncated audit prefix cannot certify that a call is still running.
    None
}

async fn snapshot(
    client: &RuntimeClient,
    id: &str,
    tx: &mpsc::Sender<Update>,
    generation: u64,
) -> bool {
    let fetched_from = Instant::now();
    let Ok(value) = client
        .get(&format!("/control/v1/workflows/{id}?limit={PAGE_LIMIT}"))
        .await
    else {
        return false;
    };
    let decode_start = Instant::now();
    let Ok(mut page) = serde_json::from_value::<Page>(value) else {
        return false;
    };
    page.fetched_from = Some(fetched_from);
    if !send(
        tx,
        generation,
        UpdateKind::DecodeUs(decode_start.elapsed().as_micros() as u64),
    )
    .await
    {
        return false;
    }
    send(tx, generation, UpdateKind::Snapshot(page)).await
}

async fn follow(options: Options, tx: mpsc::Sender<Update>, generation: u64, id: String) {
    if options.demo {
        if !send(&tx, generation, UpdateKind::Connected(true)).await {
            return;
        }
        if !send(
            &tx,
            generation,
            UpdateKind::Snapshot(Model::demo_history(&id, 901)),
        )
        .await
        {
            return;
        }
        let mut i = 0u64;
        loop {
            let event = match i % 50 {
                0 => {
                    json!({"type":"tool_started","tool_call_id":"replay","tool_name":"demo","arguments":{"read_only":true}})
                }
                10 => json!({"type":"tool_completed","tool_call_id":"replay","result":{"ok":true}}),
                20 => json!({"type":"reasoning_chunk","content":"Reasoning delta. "}),
                49 => {
                    json!({"type":"message","message_id":(901+i/50).to_string(),"role":"assistant","content":format!("{id}: completed output {}", i/50)})
                }
                _ => {
                    json!({"type":"chunk","content":format!("{id}: Streaming **Markdown** delta. ")})
                }
            };
            if !send(&tx, generation, UpdateKind::Event(event)).await {
                return;
            }
            i = i.wrapping_add(1);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let mut cursor: Option<String> = None;
    let mut needs_snapshot = true;
    loop {
        if !send(&tx, generation, UpdateKind::Reconnect).await {
            return;
        }
        if let Some(client) = native::connect(&options).await {
            // Resume ordinary transport drops without mixing snapshots and old replay.
            if needs_snapshot && !snapshot(&client, &id, &tx, generation).await {
                let _ = send(&tx, generation, UpdateKind::Connected(false)).await;
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            needs_snapshot = false;
            if let Ok(mut stream) = client.stream_workflow(&id, cursor.as_deref()).await {
                if !send(&tx, generation, UpdateKind::Connected(true)).await {
                    return;
                }
                let mut reconcile = tokio::time::interval(Duration::from_secs(5));
                reconcile.tick().await;
                let mut last_question_sync: Option<Instant> = None;
                // Subscribe first; changes during the audit read can arrive on
                // SSE and must win over the recovered state.
                let restore_on_attach = cursor.is_none();
                let restore_tools = async {
                    if restore_on_attach {
                        tokio::time::timeout(Duration::from_secs(3), running_tools(&client, &id))
                            .await.ok().flatten()
                    } else {
                        None
                    }
                };
                tokio::pin!(restore_tools);
                let mut restore_pending = true;
                loop {
                    tokio::select! {
                        tools = &mut restore_tools, if restore_pending => {
                            restore_pending = false;
                            if let Some(tools) = tools {
                                if !send(&tx, generation, UpdateKind::RunningTools(tools)).await { return; }
                            }
                        }
                        next = stream.next_event() => {
                            match next {
                                Ok(Some(envelope)) => {
                                    let next_cursor = format!("{}:{}", envelope.server_instance_id, envelope.sequence);
                                    if cursor.as_deref().and_then(|value| value.rsplit_once(':'))
                                        .is_some_and(|(instance, sequence)| instance == envelope.server_instance_id
                                            && sequence.parse::<u64>().is_ok_and(|last| envelope.sequence <= last)) { continue; }
                                    cursor = Some(next_cursor);
                                    let event = envelope.payload;
                                    let needs_question_id = event["type"] == "state"
                                        && event["wait_reason"] == "user_input"
                                        && event.get("awaiting_user_tool_call_id").is_none();
                                    // CompressionApplied follows persistence. Load the handoff
                                    // before the event clears its banner rather than waiting for polling.
                                    if event["type"] == "compression_applied" {
                                        let _ = snapshot(&client, &id, &tx, generation).await;
                                    }
                                    if let Some(compression) = ManualCompressionEvent::from_payload(&event) {
                                        if !send(&tx, generation, UpdateKind::CompressionEvent {
                                            session: id.clone(), instance: envelope.server_instance_id,
                                            sequence: envelope.sequence, event: compression,
                                        }).await { return; }
                                    }
                                    if !send(&tx, generation, UpdateKind::Event(event)).await { return; }
                                    // Older streams omit the question ID. Read it from the
                                    // authoritative snapshot instead of guessing from history.
                                    if needs_question_id && last_question_sync.is_none_or(|last| last.elapsed() >= Duration::from_secs(1)) {
                                        last_question_sync = Some(Instant::now());
                                        let _ = snapshot(&client, &id, &tx, generation).await;
                                    }
                                }
                                Ok(None) => break,
                                Err(error) => {
                                    // The client decodes reset frames as Serialization, not a reset enum.
                                    // Treat every invalid envelope as a resync; never inspect error text.
                                    if matches!(error, chatspeed_runtime_client::ClientError::Serialization(_)) {
                                        cursor = None;
                                        needs_snapshot = true;
                                        if !send(&tx, generation, UpdateKind::Reset).await { return; }
                                    }
                                    break;
                                }
                            }
                        }
                        _ = reconcile.tick() => {
                            // Bounded snapshot reconciliation closes the snapshot/subscription race,
                            // including a final durable message emitted before the stream attached.
                            if !snapshot(&client, &id, &tx, generation).await { break; }
                        }
                    }
                }
            }
        }
        if !send(&tx, generation, UpdateKind::Connected(false)).await {
            return;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}
