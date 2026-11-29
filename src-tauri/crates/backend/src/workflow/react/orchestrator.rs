use crate::ai::interaction::chat_completion::ChatState;
use crate::ai::traits::chat::MCPToolDeclaration;
use crate::db::{Agent, AgentConfig, MainStore, WorkflowMessage};
use crate::tools::{NativeToolResult, ToolCallResult, ToolCategory, ToolDefinition, ToolError};
use crate::workflow::react::child_tasks::{
    get_sub_agent_registry, render_call_mode_sub_agent_tool_result,
};
use crate::workflow::react::engine::ReActExecutor;
use crate::workflow::react::error::WorkflowEngineError;
use crate::workflow::react::events::WorkflowEvent;
use crate::workflow::react::gateway::Gateway;
use crate::workflow::react::policy::ApprovalLevel;
use crate::workflow::react::runtime_observation::{
    runtime_observation_metadata_with_visibility, RuntimeObservationLlmVisibility,
    RuntimeObservationType, RuntimeObservationUiVisibility,
};
use crate::workflow::react::types::{
    sub_agent_completion_user_error, RuntimeState, StepType, SubAgentCompletion,
};

use async_trait::async_trait;
use dashmap::DashMap;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Represents different types of background tasks for unified management
pub enum BackgroundTask {
    /// An autonomous sub-agent running its own ReAct loop
    SubAgent {
        owner_session_id: Option<String>,
        executor: Arc<Mutex<dyn ReActExecutor>>,
        lifecycle_factory: Option<Arc<dyn SubAgentFactory>>,
        output_accessible: bool,
    },
}

#[derive(Debug, Clone)]
pub struct CompletedTaskSnapshot {
    pub owner_session_id: Option<String>,
    pub output: String,
    pub output_accessible: bool,
    pub consumed: bool,
}

impl BackgroundTask {
    pub fn owner_session_id(&self) -> Option<&str> {
        match self {
            BackgroundTask::SubAgent {
                owner_session_id, ..
            } => owner_session_id.as_deref(),
        }
    }

    pub fn output_accessible(&self) -> bool {
        match self {
            BackgroundTask::SubAgent {
                output_accessible, ..
            } => *output_accessible,
        }
    }
}

lazy_static::lazy_static! {
    /// Global registry for background sub-agents.
    pub static ref BACKGROUND_TASKS: Arc<DashMap<String, BackgroundTask>> = Arc::new(DashMap::new());
    /// Terminal snapshots allow sub_agent_output to inspect sub-agents after they leave the active registry.
    pub static ref COMPLETED_BACKGROUND_TASKS: Arc<DashMap<String, CompletedTaskSnapshot>> = Arc::new(DashMap::new());
    static ref TASK_OUTPUT_THROTTLE: Arc<DashMap<String, (i64, String)>> = Arc::new(DashMap::new());
    static ref PENDING_TASK_OUTPUT_WAITS: Arc<DashMap<String, usize>> = Arc::new(DashMap::new());
}

fn remember_completed_task(
    task_id: impl Into<String>,
    owner_session_id: Option<String>,
    output: impl Into<String>,
    output_accessible: bool,
) {
    COMPLETED_BACKGROUND_TASKS.insert(
        task_id.into(),
        CompletedTaskSnapshot {
            owner_session_id,
            output: output.into(),
            output_accessible,
            consumed: false,
        },
    );
}

fn register_task_output_wait(task_id: &str) {
    PENDING_TASK_OUTPUT_WAITS
        .entry(task_id.to_string())
        .and_modify(|count| *count += 1)
        .or_insert(1);
}

fn unregister_task_output_wait(task_id: &str) {
    if let Some(mut entry) = PENDING_TASK_OUTPUT_WAITS.get_mut(task_id) {
        if *entry <= 1 {
            drop(entry);
            PENDING_TASK_OUTPUT_WAITS.remove(task_id);
        } else {
            *entry -= 1;
        }
    }
}

fn has_pending_task_output_wait(task_id: &str) -> bool {
    PENDING_TASK_OUTPUT_WAITS.contains_key(task_id)
}

fn mark_completed_task_consumed(task_id: &str) {
    if let Some(mut snapshot) = COMPLETED_BACKGROUND_TASKS.get_mut(task_id) {
        snapshot.consumed = true;
    }
}

fn sync_sub_agent_completion_consumed(
    main_store: &Arc<MainStore>,
    session_id: &str,
    task_id: &str,
) -> Result<(), WorkflowEngineError> {
    let store = main_store.as_ref();
    let Some(mut context) = store
        .get_execution_context(session_id)
        .map_err(WorkflowEngineError::Db)?
    else {
        return Ok(());
    };

    let mut changed = false;
    for completion in &mut context.pending_sub_agent_completions {
        if completion.sub_agent_id == task_id && !completion.consumed {
            completion.consumed = true;
            changed = true;
        }
    }

    if changed {
        store
            .upsert_execution_context(&context)
            .map_err(WorkflowEngineError::Db)?;
    }

    Ok(())
}

pub(crate) fn find_durable_sub_agent_completion(
    main_store: &Arc<MainStore>,
    session_id: &str,
    task_id: &str,
) -> Result<Option<SubAgentCompletion>, WorkflowEngineError> {
    let store = main_store.as_ref();
    Ok(store
        .get_execution_context(session_id)
        .map_err(WorkflowEngineError::Db)?
        .and_then(|context| {
            context
                .pending_sub_agent_completions
                .into_iter()
                .find(|completion| completion.sub_agent_id == task_id)
        }))
}

fn find_durable_completed_child_output(
    main_store: &Arc<MainStore>,
    parent_session_id: &str,
    task_id: &str,
) -> Result<Option<String>, WorkflowEngineError> {
    let store = main_store.as_ref();
    let Some(workflow) = store
        .get_workflow(task_id)
        .map_err(WorkflowEngineError::Db)?
    else {
        return Ok(None);
    };
    if workflow.parent_session_id.as_deref() != Some(parent_session_id) {
        return Ok(None);
    }

    let is_completed = store
        .get_execution_context(task_id)
        .map_err(WorkflowEngineError::Db)?
        .is_some_and(|context| context.state == RuntimeState::Completed)
        || workflow.status.eq_ignore_ascii_case("completed");
    if !is_completed {
        return Ok(None);
    }

    let snapshot = store
        .get_workflow_snapshot(task_id)
        .map_err(WorkflowEngineError::Db)?;
    Ok(extract_submit_result_payload(&snapshot.messages).map(|(result, _)| result))
}

fn build_sub_agent_completion(
    parent_session_id: &str,
    sub_agent_id: &str,
    result: &Value,
) -> SubAgentCompletion {
    SubAgentCompletion {
        sub_agent_id: sub_agent_id.to_string(),
        parent_session_id: parent_session_id.to_string(),
        status: result
            .get("status")
            .and_then(|value| value.as_str())
            .unwrap_or("completed")
            .to_string(),
        result: result
            .get("result")
            .and_then(|value| value.as_str())
            .map(str::to_string),
        summary: result
            .get("summary")
            .and_then(|value| value.as_str())
            .map(str::to_string),
        error: result
            .get("error")
            .and_then(|value| value.as_str())
            .map(str::to_string),
        tool_calls_count: result
            .get("tool_calls_count")
            .and_then(|value| value.as_u64())
            .unwrap_or(0) as usize,
        usage_summary: result
            .get("usage_summary")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok()),
        completed_at_ms: chrono::Utc::now().timestamp_millis(),
        consumed: false,
        user_error: sub_agent_completion_user_error(result),
    }
}

fn persist_sub_agent_completion(
    main_store: &Arc<MainStore>,
    expected_parent_segment_id: Option<i32>,
    completion: SubAgentCompletion,
) -> Result<bool, WorkflowEngineError> {
    main_store
        .persist_sub_agent_completion(expected_parent_segment_id, &completion)
        .map_err(WorkflowEngineError::Db)
}

fn persist_background_completion_projection(
    main_store: &Arc<MainStore>,
    parent_session_id: &str,
    sub_agent_id: &str,
    result: &Value,
) -> Result<(), WorkflowEngineError> {
    let store = main_store.as_ref();
    let segment_id = store
        .get_execution_context(parent_session_id)
        .map_err(WorkflowEngineError::Db)?
        .map(|context| context.current_segment_id)
        .unwrap_or(1);
    let status = result
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    let summary = result
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut metadata = runtime_observation_metadata_with_visibility(
        RuntimeObservationType::SubAgentCompletion,
        RuntimeObservationLlmVisibility::Hide,
        RuntimeObservationUiVisibility::Hide,
        json!({
            "sub_agent_id": sub_agent_id,
            "execution_mode": "background",
            "result": result,
            "summary": summary,
            "execution_status": status,
        }),
    );
    metadata["sub_agent_id"] = json!(sub_agent_id);
    metadata["execution_mode"] = json!("background");
    metadata["result"] = result.clone();
    metadata["summary"] = json!(summary);
    metadata["execution_status"] = json!(status);
    if let Some(user_error) = sub_agent_completion_user_error(result) {
        metadata["user_error"] = json!(user_error);
    }

    store
        .add_workflow_message(&WorkflowMessage {
            id: None,
            session_id: parent_session_id.to_string(),
            role: "user".to_string(),
            message: String::new(),
            reasoning: None,
            message_kind: "runtime_observation".to_string(),
            message_subtype: Some("sub_agent_completion".to_string()),
            segment_id,
            source_event_type: Some("sub_agent_completed".to_string()),
            metadata: Some(metadata),
            attached_context: None,
            step_type: Some(StepType::Observe.to_string()),
            step_index: 0,
            is_error: false,
            error_type: None,
            created_at: None,
        })
        .map_err(WorkflowEngineError::Db)?;
    Ok(())
}

fn extract_submit_result_payload(messages: &[WorkflowMessage]) -> Option<(String, String)> {
    messages.iter().rev().find_map(|message| {
        if message.role != "tool" {
            return None;
        }

        let metadata = message.metadata.as_ref()?;
        if metadata.get("tool_name").and_then(|value| value.as_str())
            != Some(crate::tools::TOOL_SUBMIT_RESULT)
        {
            return None;
        }

        let structured = metadata.get("structured_content")?;
        let result = structured.get("result").and_then(|value| value.as_str())?;
        let summary = structured
            .get("summary")
            .and_then(|value| value.as_str())
            .unwrap_or(result);

        Some((result.to_string(), summary.to_string()))
    })
}

fn build_terminal_sub_agent_result(
    main_store: &MainStore,
    task_id: &str,
    final_state: crate::workflow::react::types::WorkflowState,
    run_result: &Result<(), WorkflowEngineError>,
    messages: &[WorkflowMessage],
) -> Result<Value, WorkflowEngineError> {
    let tool_calls_count = messages
        .iter()
        .filter(|message| message.role == "tool")
        .count();

    let mut result = match run_result {
        Ok(_) => {
            let status = if final_state == crate::workflow::react::types::WorkflowState::Cancelled {
                "cancelled"
            } else {
                "completed"
            };
            let (result, summary) = extract_submit_result_payload(messages).unwrap_or_else(|| {
                (
                    "Sub-agent completed".to_string(),
                    "Sub-agent completed".to_string(),
                )
            });
            json!({
                "status": status,
                "task_id": task_id,
                "result": result,
                "summary": summary,
                "tool_calls_count": tool_calls_count
            })
        }
        Err(error) => {
            let status = if matches!(error, WorkflowEngineError::Cancelled(_))
                || final_state == crate::workflow::react::types::WorkflowState::Cancelled
            {
                "cancelled"
            } else {
                "failed"
            };
            let terminal = error.terminal_error();
            json!({
                "status": status,
                "task_id": task_id,
                "error": error.to_string(),
                "error_type": terminal.error_type,
                "error_metadata": terminal.metadata,
                "tool_calls_count": tool_calls_count
            })
        }
    };

    if let Ok(Some(context)) = main_store.get_execution_context(task_id) {
        if let Some(current) = context.current_context_tokens {
            result["current_context_tokens"] = json!(current);
        }
        if let Some(max) = context.max_context_tokens.filter(|max| *max > 0) {
            result["max_context_tokens"] = json!(max);
        }
    }

    let terminal_status = result
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("failed");
    let task_run_id = format!("{task_id}:task:1");
    let root_session_id = main_store
        .get_workflow(task_id)
        .ok()
        .flatten()
        .and_then(|workflow| workflow.parent_session_id)
        .unwrap_or_else(|| task_id.to_string());
    let root_task_run_id = main_store
        .workflow_current_task_run_id(&root_session_id)
        .unwrap_or_else(|_| format!("{root_session_id}:task:1"));
    let duration_ms = main_store
        .workflow_started_at_ms(task_id)
        .ok()
        .flatten()
        .map(|started_at_ms| (chrono::Utc::now().timestamp_millis() - started_at_ms).max(0));
    let usage_summary = main_store
        .summarize_workflow_task_usage(
            task_id,
            &task_run_id,
            &root_session_id,
            &root_task_run_id,
            terminal_status,
            duration_ms,
        )
        .map_err(|error| {
            WorkflowEngineError::General(format!(
                "finalize sub-agent usage summary for {task_id}: {error}"
            ))
        })?;
    main_store
        .upsert_workflow_task_usage(
            task_id,
            &task_run_id,
            &root_session_id,
            &root_task_run_id,
            terminal_status,
            None,
            None,
            usage_summary.duration_ms,
            &usage_summary,
        )
        .map_err(|error| {
            WorkflowEngineError::General(format!(
                "persist sub-agent usage summary for {task_id}: {error}"
            ))
        })?;
    result["usage_summary"] = serde_json::to_value(usage_summary).map_err(|error| {
        WorkflowEngineError::General(format!(
            "serialize sub-agent usage summary for {task_id}: {error}"
        ))
    })?;

    Ok(result)
}

async fn build_terminal_sub_agent_result_async(
    main_store: Arc<MainStore>,
    task_id: String,
    final_state: crate::workflow::react::types::WorkflowState,
    run_result: Result<(), WorkflowEngineError>,
    messages: Vec<WorkflowMessage>,
) -> Result<Value, WorkflowEngineError> {
    tokio::task::spawn_blocking(move || {
        build_terminal_sub_agent_result(
            main_store.as_ref(),
            &task_id,
            final_state,
            &run_result,
            &messages,
        )
    })
    .await
    .map_err(|error| {
        WorkflowEngineError::General(format!("join sub-agent usage finalization: {error}"))
    })?
}

fn render_task_output(result: &Value) -> String {
    match result.get("status").and_then(|value| value.as_str()) {
        Some("completed") => result
            .get("result")
            .and_then(|value| value.as_str())
            .or_else(|| result.get("summary").and_then(|value| value.as_str()))
            .unwrap_or("Sub-agent completed")
            .to_string(),
        Some("failed" | "cancelled" | "interrupted") => result
            .get("error")
            .and_then(|value| value.as_str())
            .or_else(|| result.get("summary").and_then(|value| value.as_str()))
            .unwrap_or("Sub-agent did not complete successfully")
            .to_string(),
        _ => result
            .get("summary")
            .and_then(|value| value.as_str())
            .unwrap_or("Sub-agent completed")
            .to_string(),
    }
}

async fn cleanup_registered_sub_agent(session_id: &str, source: &str) {
    let lifecycle_factory = BACKGROUND_TASKS
        .get(session_id)
        .and_then(|task| match task.value() {
            BackgroundTask::SubAgent {
                lifecycle_factory, ..
            } => lifecycle_factory.clone(),
        });
    if let Some(factory) = lifecycle_factory {
        factory.cleanup_session(session_id, source).await;
    } else {
        crate::workflow::react::manager::WorkflowManager::unregister_session_signal_tx_with_source(
            session_id, source,
        );
        get_sub_agent_registry().unregister_sub_agent(session_id);
        TASK_OUTPUT_THROTTLE.remove(session_id);
        BACKGROUND_TASKS.remove(session_id);
    }
}

async fn cleanup_sub_agent_runtime(
    session_id: &str,
    gateway: &Arc<dyn Gateway>,
    workflow_manager: &Arc<crate::workflow::react::manager::WorkflowManager>,
    source: &str,
) {
    get_sub_agent_registry().unregister_sub_agent(session_id);
    TASK_OUTPUT_THROTTLE.remove(session_id);
    BACKGROUND_TASKS.remove(session_id);
    workflow_manager.remove_session(session_id);
    crate::workflow::react::manager::WorkflowManager::unregister_session_signal_tx_with_source(
        session_id, source,
    );
    gateway.unregister_session_input(session_id).await;
}

async fn recover_terminal_sub_agent_finalization(main_store: &Arc<MainStore>, task_id: &str) {
    cleanup_registered_sub_agent(task_id, "recover_terminal_sub_agent_finalization").await;

    // A completed child can no longer make progress in memory. Its child workflow state and
    // usage snapshot are durable, so hand the remaining idempotent parent projection to the
    // same recovery path used after an application restart.
    if let Err(error) =
        crate::commands::workflow::reconcile_terminal_child_workflow(main_store.as_ref(), task_id)
    {
        log::error!(
            "[Workflow][session={}][phase=sub_agent_completion] Deferred terminal-finalization recovery failed: {}",
            task_id,
            error
        );
    }
}

fn append_sub_agent_event(
    main_store: &Arc<MainStore>,
    event: WorkflowEvent,
) -> Result<(), WorkflowEngineError> {
    let store = main_store.as_ref();
    store
        .append_workflow_event(&event)
        .map_err(WorkflowEngineError::Db)?;
    Ok(())
}

fn filter_sub_agent_tool_ids(tools_json: Option<&str>) -> Option<String> {
    let mut tools = tools_json.and_then(|tools| serde_json::from_str::<Vec<String>>(tools).ok())?;
    tools.retain(|tool| {
        // Nested delegation is not supported. Bash remains controlled by the child
        // agent's own tool configuration and inherited security snapshot.
        tool != crate::tools::TOOL_SUB_AGENT_RUN && tool != crate::tools::TOOL_SUB_AGENT_OUTPUT
    });
    serde_json::to_string(&tools).ok()
}

/// Shell approval is expressed through `shell_policy`, so `bash` must never become an ordinary
/// auto-approved sub-agent tool.
fn strip_bash_auto_approve(tools_json: Option<&str>) -> Option<String> {
    let mut tools = tools_json.and_then(|tools| serde_json::from_str::<Vec<String>>(tools).ok())?;
    tools.retain(|tool| tool != crate::tools::TOOL_BASH);
    serde_json::to_string(&tools).ok()
}

fn filter_sub_agent_mcp_config(
    config: Option<crate::db::McpToolConfig>,
) -> Option<crate::db::McpToolConfig> {
    let mut config = config?;
    config.available.retain(|tool| {
        tool != crate::tools::TOOL_BASH
            && tool != crate::tools::TOOL_SUB_AGENT_RUN
            && tool != crate::tools::TOOL_SUB_AGENT_OUTPUT
            && tool != crate::tools::TOOL_PLAN_NOTE
    });
    config.normalize();
    Some(config)
}

fn is_task_output_id(task_id: &str) -> bool {
    task_id.starts_with("subagent_")
}

fn format_available_task_ids_for_owner(owner_session_id: &str) -> String {
    let mut task_ids: Vec<String> = BACKGROUND_TASKS
        .iter()
        .filter_map(|entry| {
            if entry.value().owner_session_id() == Some(owner_session_id)
                && entry.value().output_accessible()
            {
                Some(format!("{} (active)", entry.key()))
            } else {
                None
            }
        })
        .chain(COMPLETED_BACKGROUND_TASKS.iter().filter_map(|entry| {
            if entry.value().owner_session_id.as_deref() == Some(owner_session_id)
                && entry.value().output_accessible
            {
                Some(format!("{} (completed)", entry.key()))
            } else {
                None
            }
        }))
        .collect();
    task_ids.sort();
    task_ids.dedup();

    if task_ids.is_empty() {
        "No sub-agent IDs are currently available in this session. Start a background sub-agent first.".to_string()
    } else {
        format!(
            "Currently accessible sub-agent IDs for this session: {}.",
            task_ids.join(", ")
        )
    }
}

pub fn clear_completed_background_tasks_for_owner(owner_session_id: &str) {
    let task_ids = COMPLETED_BACKGROUND_TASKS
        .iter()
        .filter_map(|entry| {
            (entry.value().owner_session_id.as_deref() == Some(owner_session_id))
                .then(|| entry.key().clone())
        })
        .collect::<Vec<_>>();
    for task_id in task_ids {
        COMPLETED_BACKGROUND_TASKS.remove(&task_id);
        TASK_OUTPUT_THROTTLE.remove(&task_id);
        PENDING_TASK_OUTPUT_WAITS.remove(&task_id);
    }
}

pub fn list_background_task_ids_for_owner(owner_session_id: &str) -> Vec<String> {
    BACKGROUND_TASKS
        .iter()
        .filter_map(|entry| {
            if entry.value().owner_session_id() == Some(owner_session_id)
                && entry.value().output_accessible()
            {
                Some(entry.key().clone())
            } else {
                None
            }
        })
        .collect()
}

fn validate_task_access(current_session_id: &str, task_id: &str) -> Result<(), ToolError> {
    if !is_task_output_id(task_id) {
        return Err(ToolError::InvalidParams(
            "task_id must be a sub-agent id starting with 'subagent_'".to_string(),
        ));
    }

    if let Some(task) = BACKGROUND_TASKS.get(task_id) {
        if task.value().owner_session_id() == Some(current_session_id) {
            return Ok(());
        }
        if !task.value().output_accessible() {
            return Err(ToolError::ExecutionFailed(
                format!(
                    "Task {} is not accessible from the current session.",
                    task_id
                )
                .into(),
            ));
        }
        return Err(ToolError::ExecutionFailed(
            format!(
                "Task {} is not accessible from the current session.",
                task_id
            )
            .into(),
        ));
    }

    if let Some(snapshot) = COMPLETED_BACKGROUND_TASKS.get(task_id) {
        if snapshot.owner_session_id.as_deref() == Some(current_session_id) {
            return Ok(());
        }
        if !snapshot.output_accessible {
            return Err(ToolError::ExecutionFailed(
                format!(
                    "Task {} is not accessible from the current session.",
                    task_id
                )
                .into(),
            ));
        }
        return Err(ToolError::ExecutionFailed(
            format!(
                "Task {} is not accessible from the current session.",
                task_id
            )
            .into(),
        ));
    }

    Ok(())
}

pub async fn stop_background_task(task_id: &str, chat_state: Option<&Arc<ChatState>>) -> bool {
    let Some((_, task)) = BACKGROUND_TASKS.remove(task_id) else {
        return false;
    };

    match task {
        BackgroundTask::SubAgent {
            owner_session_id,
            lifecycle_factory,
            output_accessible,
            ..
        } => {
            let lifecycle_factory_for_cleanup = lifecycle_factory;
            if let Some(chat_state) = chat_state {
                let mut chats = chat_state.chats.lock().await;
                if let Some(protocol_chats) = chats.get_mut(&crate::ccproxy::ChatProtocol::OpenAI) {
                    if let Some(chat) = protocol_chats.get_mut(task_id) {
                        chat.set_stop_flag(true).await;
                    }
                }
            }

            if let Err(error) =
                crate::workflow::react::manager::WorkflowManager::send_signal_to_session(
                    task_id,
                    serde_json::json!({ "type": "stop" }).to_string(),
                )
                .await
            {
                log::warn!(
                    "[Workflow][session={}][phase=cleanup] Failed to send stop signal to sub-agent session: {}",
                    task_id,
                    error
                );
            }
            if let Some(factory) = lifecycle_factory_for_cleanup {
                factory
                    .cleanup_session(task_id, "stop_background_task.cancel_sub_agent")
                    .await;
            } else {
                crate::workflow::react::manager::WorkflowManager::unregister_session_signal_tx_with_source(
                    task_id,
                    "stop_background_task.cancel_sub_agent",
                );
                get_sub_agent_registry().unregister_sub_agent(task_id);
                TASK_OUTPUT_THROTTLE.remove(task_id);
            }
            remember_completed_task(
                task_id,
                owner_session_id,
                format!("Sub-agent {} has been cancelled.", task_id),
                output_accessible,
            );
            get_sub_agent_registry().unregister_sub_agent(task_id);
            true
        }
    }
}

#[async_trait]
pub trait SubAgentFactory: Send + Sync {
    async fn cleanup_session(&self, _session_id: &str, _source: &str) {}

    /// Creates a new executor instance for a sub-agent with specialized configurations.
    async fn create_executor(
        &self,
        agent_id: &str,
        session_id: &str,
        task: &str,
        subagent_type: &str,
        parent_session_id: Option<&str>,
    ) -> Result<Arc<Mutex<dyn ReActExecutor>>, WorkflowEngineError>;
}

/// The default factory used to spawn sub-agents within the ReAct system
pub struct DefaultSubAgentFactory {
    pub main_store: Arc<MainStore>,
    pub chat_state: Arc<ChatState>,
    pub gateway: Arc<dyn Gateway>,
    pub workflow_manager: Arc<crate::workflow::react::manager::WorkflowManager>,
    pub app_data_dir: PathBuf,
    pub tsid_generator: Arc<crate::libs::tsid::TsidGenerator>,
}

#[async_trait]
impl SubAgentFactory for DefaultSubAgentFactory {
    async fn cleanup_session(&self, session_id: &str, source: &str) {
        cleanup_sub_agent_runtime(session_id, &self.gateway, &self.workflow_manager, source).await;
    }

    async fn create_executor(
        &self,
        agent_id: &str,
        session_id: &str,
        task: &str,
        subagent_type: &str,
        parent_session_id: Option<&str>,
    ) -> Result<Arc<Mutex<dyn ReActExecutor>>, WorkflowEngineError> {
        let mut agent_config = {
            let store = self.main_store.as_ref();
            store.get_agent(agent_id)?.ok_or_else(|| {
                WorkflowEngineError::General(format!("Agent config {} not found", agent_id))
            })?
        };
        agent_config.available_tools =
            filter_sub_agent_tool_ids(agent_config.available_tools.as_deref());
        agent_config.auto_approve = filter_sub_agent_tool_ids(agent_config.auto_approve.as_deref());
        // Shell approval belongs to shell_policy, never to the ordinary auto-approve set.
        agent_config.auto_approve = strip_bash_auto_approve(agent_config.auto_approve.as_deref());
        let mcp_config = agent_config
            .mcp_tool_exposure
            .as_deref()
            .and_then(|config| serde_json::from_str(config).ok());
        let filtered_mcp_config = filter_sub_agent_mcp_config(mcp_config);
        agent_config.mcp_tool_exposure =
            filtered_mcp_config.and_then(|config| serde_json::to_string(&config).ok());

        // The parent session stays the workspace authority for every child. Authorized
        // roots gate reads as well as writes, so a read-only child needs them too.
        let inherited_parent_config = parent_session_id.and_then(|parent_session_id| {
            let store = self.main_store.as_ref();
            store
                .get_workflow_snapshot(parent_session_id)
                .ok()
                .and_then(|snapshot| snapshot.workflow.agent_config)
                .and_then(|config_json| AgentConfig::from_json(&config_json))
        });
        let inherited_allowed_paths = inherited_parent_config
            .as_ref()
            .and_then(|config| config.allowed_paths.clone());

        if let Some(paths) = inherited_allowed_paths.clone() {
            agent_config.allowed_paths = serde_json::to_string(&paths).ok();
        }

        let workflow_allowed_paths = inherited_allowed_paths.or_else(|| {
            agent_config
                .allowed_paths
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
        });
        let runtime_allowed_paths = workflow_allowed_paths
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>();

        let configured_approval_level = agent_config.approval_level.clone();
        let effective_approval_level = if configured_approval_level.as_deref() == Some("inherit")
            && agent_config.role.as_deref() == Some("child")
        {
            inherited_parent_config
                .as_ref()
                .and_then(|config| config.approval_level.as_deref())
                .unwrap_or("default")
        } else {
            configured_approval_level.as_deref().unwrap_or("default")
        };
        agent_config.approval_level = Some(effective_approval_level.to_string());

        let workflow_config = AgentConfig {
            mode: if agent_config.role.as_deref() == Some("child") {
                None
            } else {
                Some(agent_config.mode.clone().unwrap_or_default())
            },
            personality: agent_config.personality.clone(),
            allowed_paths: workflow_allowed_paths,
            // The child's own rules stay authoritative; the parent only contributes
            // non-conflicting Allow rules, so the workflow shell policy stays cumulative.
            shell_policy: crate::commands::workflow::merge_shell_allow_rules(
                agent_config
                    .shell_policy
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok()),
                inherited_parent_config
                    .as_ref()
                    .and_then(|config| config.shell_policy.clone()),
            ),
            sandbox_config: inherited_parent_config
                .as_ref()
                .and_then(|config| config.sandbox_config.clone())
                .or_else(|| {
                    agent_config
                        .sandbox_config
                        .as_deref()
                        .and_then(|s| serde_json::from_str(s).ok())
                }),
            sandbox_execution_mode: inherited_parent_config
                .as_ref()
                .and_then(|config| config.sandbox_execution_mode.clone())
                .or_else(|| Some(agent_config.sandbox_execution_mode.clone())),
            sandbox_scheme_id: inherited_parent_config
                .as_ref()
                .and_then(|config| config.sandbox_scheme_id.clone())
                .or_else(|| agent_config.sandbox_scheme_id.clone()),
            sandbox_override: inherited_parent_config
                .as_ref()
                .and_then(|config| config.sandbox_override)
                .or(Some(true)),
            approval_level: Some(effective_approval_level.to_string()),
            auto_approve: agent_config
                .auto_approve
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok()),
            auto_approve_plan: None,
            auto_compress: Some(false),
            unlimited_retry: None,
            available_tools: agent_config
                .available_tools
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok()),
            task_tracking_enabled: Some(agent_config.task_tracking_enabled),
            final_audit: agent_config.final_audit,
            final_review_mode: Some(
                if agent_config.final_audit.unwrap_or(false) {
                    "sub_agent_review"
                } else {
                    "off"
                }
                .to_string(),
            ),
            skill_enabled: agent_config.skill_enabled,
            selected_skills: agent_config
                .selected_skills
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok()),
            mcp_tool_exposure: agent_config
                .mcp_tool_exposure
                .as_deref()
                .and_then(|config| serde_json::from_str(config).ok()),
            phase: None,
            models: agent_config.models.clone(),
            max_contexts: agent_config.max_contexts,
            report_required_sections: agent_config
                .report_required_sections
                .as_deref()
                .and_then(|sections| serde_json::from_str(sections).ok()),
        };

        let runtime = {
            let store = self.main_store.as_ref();
            store.db_runtime()?
        };
        MainStore::create_workflow_with_runtime(
            runtime.clone(),
            session_id.to_string(),
            task.to_string(),
            agent_config.id.clone(),
            Some(workflow_config.to_json()),
            parent_session_id.map(str::to_string),
        )
        .await?;
        MainStore::add_workflow_message_with_runtime(
            runtime,
            WorkflowMessage {
                id: None,
                session_id: session_id.to_string(),
                role: "user".to_string(),
                message: task.to_string(),
                reasoning: None,
                message_kind: "message".to_string(),
                message_subtype: Some("delegated_task".to_string()),
                segment_id: 1,
                source_event_type: Some("sub_agent_started".to_string()),
                metadata: Some(json!({
                    "type": "delegated_task",
                    "parentSessionId": parent_session_id,
                    "subagentType": subagent_type
                })),
                attached_context: None,
                step_type: None,
                step_index: 0,
                is_error: false,
                error_type: None,
                created_at: None,
            },
        )
        .await?;

        let (signal_tx, signal_rx) = tokio::sync::mpsc::channel(32);

        let mut policy = if subagent_type == "Planning" {
            crate::workflow::react::policy::ExecutionPolicy::planning()
        } else {
            crate::workflow::react::policy::ExecutionPolicy::standard()
        };
        policy.approval_level = agent_config
            .approval_level
            .as_deref()
            .and_then(|level| level.parse::<ApprovalLevel>().ok())
            .unwrap_or_else(|| {
                if let Some(level) = agent_config.approval_level.as_deref() {
                    log::warn!(
                        "[Workflow][session={}] Invalid sub-agent approval level '{}'; using default",
                        session_id,
                        level
                    );
                }
                ApprovalLevel::Default
            });
        let auto_compress_enabled = false;

        let executor: Arc<Mutex<dyn ReActExecutor>> = if subagent_type == "Planning" {
            Arc::new(Mutex::new(
                crate::workflow::react::planners::PlanningExecutor::new(
                    session_id.to_string(),
                    self.main_store.clone(),
                    self.chat_state.clone(),
                    self.gateway.clone(),
                    Arc::new(DefaultSubAgentFactory {
                        main_store: self.main_store.clone(),
                        chat_state: self.chat_state.clone(),
                        gateway: self.gateway.clone(),
                        workflow_manager: self.workflow_manager.clone(),
                        app_data_dir: self.app_data_dir.clone(),
                        tsid_generator: self.tsid_generator.clone(),
                    }),
                    agent_config,
                    runtime_allowed_paths,
                    self.app_data_dir.clone(),
                    Some(subagent_type.to_string()),
                    Some(signal_rx),
                    self.tsid_generator.clone(),
                    self.chat_state.tool_manager.clone(),
                    auto_compress_enabled,
                    policy,
                ),
            ))
        } else {
            Arc::new(Mutex::new(
                crate::workflow::react::runners::ExecutionExecutor::new(
                    session_id.to_string(),
                    self.main_store.clone(),
                    self.chat_state.clone(),
                    self.gateway.clone(),
                    Arc::new(DefaultSubAgentFactory {
                        main_store: self.main_store.clone(),
                        chat_state: self.chat_state.clone(),
                        gateway: self.gateway.clone(),
                        workflow_manager: self.workflow_manager.clone(),
                        app_data_dir: self.app_data_dir.clone(),
                        tsid_generator: self.tsid_generator.clone(),
                    }),
                    agent_config,
                    runtime_allowed_paths,
                    self.app_data_dir.clone(),
                    Some(subagent_type.to_string()),
                    Some(signal_rx),
                    self.tsid_generator.clone(),
                    self.chat_state.tool_manager.clone(),
                    auto_compress_enabled,
                    policy,
                ),
            ))
        };

        self.gateway
            .register_session_input(session_id.to_string(), signal_tx.clone())
            .await?;
        crate::workflow::react::manager::WorkflowManager::register_session_signal_tx_with_source(
            session_id.to_string(),
            signal_tx,
            "DefaultSubAgentFactory.create_executor",
        );
        if let Err(error) = self.workflow_manager.register_session(
            session_id.to_string(),
            executor.clone(),
            crate::workflow::react::manager::ManagedSessionStatus::Active,
        ) {
            self.gateway.unregister_session_input(session_id).await;
            crate::workflow::react::manager::WorkflowManager::unregister_session_signal_tx_with_source(
                session_id,
                "DefaultSubAgentFactory.create_executor.rollback",
            );
            return Err(WorkflowEngineError::General(error.to_string()));
        }

        Ok(executor)
    }
}

/// Task tool for spawning autonomous sub-agents (Full Spec Clone)
pub struct TaskTool {
    executor_factory: Arc<dyn SubAgentFactory>,
    main_store: Arc<MainStore>,
    gateway: Arc<dyn Gateway>,
    tsid_generator: Arc<crate::libs::tsid::TsidGenerator>,
    parent_session_id: Option<String>,
    child_agents: Vec<Agent>,
}

impl TaskTool {
    pub fn new(
        factory: Arc<dyn SubAgentFactory>,
        main_store: Arc<MainStore>,
        gateway: Arc<dyn Gateway>,
        tsid_generator: Arc<crate::libs::tsid::TsidGenerator>,
    ) -> Self {
        Self {
            executor_factory: factory,
            main_store,
            gateway,
            tsid_generator,
            parent_session_id: None,
            child_agents: Vec::new(),
        }
    }

    pub fn with_parent_session(mut self, parent_session_id: String) -> Self {
        self.parent_session_id = Some(parent_session_id);
        self
    }

    pub fn with_child_agents(mut self, child_agents: Vec<Agent>) -> Self {
        self.child_agents = child_agents
            .into_iter()
            .filter(|agent| {
                agent.sub_agent_role.as_deref()
                    != Some(crate::db::agent::SUB_AGENT_ROLE_FINAL_REVIEWER)
            })
            .collect();
        self
    }
}

pub async fn spawn_call_sub_agent(
    executor_factory: Arc<dyn SubAgentFactory>,
    main_store: Arc<MainStore>,
    _gateway: Arc<dyn Gateway>,
    tsid_generator: Arc<crate::libs::tsid::TsidGenerator>,
    parent_session_id: String,
    child_agent: Agent,
    description: &str,
    prompt: &str,
) -> Result<Value, WorkflowEngineError> {
    let task_id = format!(
        "subagent_{}",
        tsid_generator
            .generate()
            .map_err(|e| WorkflowEngineError::General(e.to_string()))?
    );

    let sub_executor = executor_factory
        .create_executor(
            &child_agent.id,
            &task_id,
            prompt,
            &child_agent.name,
            Some(parent_session_id.as_str()),
        )
        .await
        .map_err(|e| {
            WorkflowEngineError::General(format!("Failed to create sub-executor: {}", e))
        })?;

    {
        let mut guard = sub_executor.lock().await;
        if let Err(error) = guard.init().await {
            executor_factory
                .cleanup_session(&task_id, "spawn_call_sub_agent.init_failed")
                .await;
            return Err(error);
        }
    }

    get_sub_agent_registry().register_sub_agent(task_id.clone(), parent_session_id.clone());
    if let Err(e) = append_sub_agent_event(
        &main_store,
        WorkflowEvent::sub_agent_started(
            parent_session_id.clone(),
            task_id.clone(),
            "call".to_string(),
        ),
    ) {
        log::warn!(
            "[Workflow][session={}][parent={}][phase=sub_agent_start] Failed to persist sub-agent event: {}",
            task_id,
            parent_session_id,
            e
        );
    }

    let exec_clone = sub_executor.clone();
    let task_id_clone = task_id.clone();
    let main_store_clone = main_store.clone();
    let expected_parent_segment_id = main_store
        .get_execution_context(&parent_session_id)
        .ok()
        .flatten()
        .map(|context| context.current_segment_id);
    BACKGROUND_TASKS.insert(
        task_id.clone(),
        BackgroundTask::SubAgent {
            owner_session_id: Some(parent_session_id.clone()),
            executor: sub_executor,
            lifecycle_factory: Some(executor_factory.clone()),
            output_accessible: false,
        },
    );
    let executor_factory_for_cleanup = executor_factory.clone();
    tokio::spawn(async move {
        log::info!(
            "[Workflow][session={}][parent={}][phase=sub_agent_run][event=run_loop_started] Call-mode sub-agent task started",
            task_id_clone,
            parent_session_id
        );
        let (result, final_state, messages) = {
            let mut guard = exec_clone.lock().await;
            let result = guard.run_loop().await;
            let final_state = guard.state();
            let messages = guard.messages();
            log::info!(
                "[Workflow][session={}][parent={}][phase=sub_agent_run][event=run_loop_finished] Call-mode sub-agent task finished; result_is_err={}, final_state={:?}, message_count={}",
                task_id_clone,
                parent_session_id,
                result.is_err(),
                final_state,
                messages.len()
            );
            (result, final_state, messages)
        };
        let completion_result = match build_terminal_sub_agent_result_async(
            main_store_clone.clone(),
            task_id_clone.clone(),
            final_state.clone(),
            result,
            messages,
        )
        .await
        {
            Ok(result) => result,
            Err(error) => {
                log::error!(
                    "[Workflow][session={}][parent={}][phase=sub_agent_completion] Usage finalization failed; terminal result will not be projected: {}",
                    task_id_clone,
                    parent_session_id,
                    error
                );
                recover_terminal_sub_agent_finalization(&main_store_clone, &task_id_clone).await;
                return;
            }
        };

        let completion_status = completion_result
            .get("status")
            .and_then(|value| value.as_str())
            .unwrap_or("completed")
            .to_string();
        let completion =
            build_sub_agent_completion(&parent_session_id, &task_id_clone, &completion_result);
        let projected = match persist_sub_agent_completion(
            &main_store_clone,
            expected_parent_segment_id,
            completion,
        ) {
            Ok(projected) => projected,
            Err(error) => {
                log::error!(
                    "[Workflow][session={}][parent={}][phase=sub_agent_completion] Durable sub-agent completion projection failed; terminal result will not be signaled: {}",
                    task_id_clone,
                    parent_session_id,
                    error
                );
                recover_terminal_sub_agent_finalization(&main_store_clone, &task_id_clone).await;
                return;
            }
        };
        if !projected {
            cleanup_registered_sub_agent(
                &task_id_clone,
                "spawn_call_sub_agent.completion_not_projected",
            )
            .await;
            return;
        }

        if let Err(error) = append_sub_agent_event(
            &main_store_clone,
            WorkflowEvent::sub_agent_completed(
                parent_session_id.clone(),
                task_id_clone.clone(),
                completion_status,
                completion_result.clone(),
            ),
        ) {
            log::error!(
                "[Workflow][session={}][parent={}][phase=sub_agent_completion] Durable sub-agent completion event failed; terminal result will not be signaled: {}",
                task_id_clone,
                parent_session_id,
                error
            );
            recover_terminal_sub_agent_finalization(&main_store_clone, &task_id_clone).await;
            return;
        }

        if let Err(e) = crate::workflow::react::manager::WorkflowManager::send_signal_to_session(
            &parent_session_id,
            json!({
                "type": "sub_agent_complete",
                "sub_agent_id": task_id_clone,
                "result": completion_result
            })
            .to_string(),
        )
        .await
        {
            log::warn!(
                "[Workflow][session={}][parent={}][phase=sub_agent_completion] Live signal delivery failed; durable completion will be replayed on recovery: {}",
                task_id_clone,
                parent_session_id,
                e
            );
        }

        log::info!(
            "[Workflow][session={}][parent={}][phase=sub_agent_completion][event=cleanup_start] Cleaning up terminal call-mode sub-agent; completion_status={}",
            task_id_clone,
            parent_session_id,
            completion_result
                .get("status")
                .and_then(|value| value.as_str())
                .unwrap_or("completed")
        );
        executor_factory_for_cleanup
            .cleanup_session(&task_id_clone, "spawn_call_sub_agent.terminal_cleanup")
            .await;
    });

    Ok(json!({
        "status": "waiting",
        "task_id": task_id,
        "agent_name": child_agent.name,
        "task": prompt,
        "message": format!("Task '{}' has been spawned. Parent workflow will wait for completion.", description)
    }))
}

#[async_trait]
impl ToolDefinition for TaskTool {
    fn name(&self) -> &str {
        crate::tools::TOOL_SUB_AGENT_RUN
    }

    fn description(&self) -> &str {
        "Launch one of the pre-configured child agents owned by the current primary agent. \
        Each child agent has its own prompt, model setup, and tool permissions. \
        Prefer child_agent_name when selecting the child agent; use child_agent_id only as a fallback. \
        The prompt must contain a clear objective, the exact scope to investigate or implement, relevant constraints, \
        and the expected output format or success criteria. \
        Include all known files, modules, open questions, and hypotheses to check in that first prompt whenever possible so the child can explore efficiently in one pass. \
        If the child agent must return structured findings, explicitly state which facts, files, risks, or conclusions must be included. \
        After a call-mode child returns, the parent should consume that result before doing more broad exploration; only re-open exploration if the child result leaves a concrete unresolved gap. \
        execution_mode is required for new delegations. Use execution_mode='call' only when the parent must wait for that specific child result before choosing its next action. \
        Use execution_mode='background' for independent work that may run concurrently, and include it explicitly in every parallel sub_agent_run call. \
        Never claim parallel execution until every corresponding tool result reports a distinct task_id with a running or waiting status."
    }

    fn category(&self) -> ToolCategory {
        ToolCategory::System
    }

    fn scope(&self) -> crate::tools::ToolScope {
        crate::tools::ToolScope::Workflow
    }

    fn tool_calling_spec(&self) -> MCPToolDeclaration {
        let child_agent_ids: Vec<String> = self
            .child_agents
            .iter()
            .map(|agent| agent.id.clone())
            .collect();
        let child_agent_names: Vec<String> = self
            .child_agents
            .iter()
            .map(|agent| agent.name.clone())
            .collect();
        let child_agent_descriptions = self
            .child_agents
            .iter()
            .map(|agent| {
                let description = agent
                    .description
                    .as_deref()
                    .unwrap_or("No description provided");
                format!("{}: {} ({})", agent.id, agent.name, description)
            })
            .collect::<Vec<_>>()
            .join("\n");

        MCPToolDeclaration {
            name: self.name().to_string(),
            description: if child_agent_descriptions.is_empty() {
                format!(
                    "{}\n\nNo child agents are currently configured for this primary agent.",
                    self.description()
                )
            } else {
                format!(
                    "{}\n\nAvailable child agents:\n{}",
                    self.description(),
                    child_agent_descriptions
                )
            },
            input_schema: json!({
                "type": "object",
                "properties": {
                    "description": { "type": "string", "description": "A short (3-5 word) description of the task" },
                    "prompt": { "type": "string", "description": "A complete delegation brief for the child agent. Include the objective, exact scope, relevant context, constraints, known files/modules/questions to inspect, and what the final output must contain." },
                    "child_agent_name": {
                        "type": "string",
                        "enum": child_agent_names,
                        "description": "Preferred selector. Use the exact displayed child agent name instead of manually copying an opaque id. Provide either child_agent_name or child_agent_id."
                    },
                    "child_agent_id": {
                        "type": "string",
                        "enum": child_agent_ids,
                        "description": "Fallback selector. Use only if child_agent_name is unavailable. Provide either child_agent_name or child_agent_id."
                    },
                    "execution_mode": {
                        "type": "string",
                        "enum": ["call", "background"],
                        "description": "Required for new delegations. Use 'call' only when the parent must wait for this child before choosing its next action. Use 'background' for independent work that may run concurrently. Include this field explicitly in every parallel sub_agent_run call."
                    }
                },
                "required": ["description", "prompt", "execution_mode"]
            }),
            output_schema: None,
            disabled: false,
            scope: Some(self.scope()),
        }
    }

    async fn call(&self, params: Value) -> NativeToolResult {
        let description = params["description"].as_str().unwrap_or("sub-task");
        let prompt = params["prompt"]
            .as_str()
            .ok_or(ToolError::InvalidParams("prompt is required".to_string()))?;
        let execution_mode = match params["execution_mode"].as_str() {
            Some(mode) => mode,
            None => {
                // Keep legacy calls recoverable, but make the implicit blocking behavior visible.
                log::warn!(
                    "[Workflow][session={:?}][phase=sub_agent_run] execution_mode was omitted; using legacy call mode",
                    self.parent_session_id
                );
                "call"
            }
        };
        if !matches!(execution_mode, "call" | "background") {
            return Err(ToolError::InvalidParams(format!(
                "execution_mode must be either 'call' or 'background', got '{}'",
                execution_mode
            )));
        }

        let available_child_agents = self
            .child_agents
            .iter()
            .map(|agent| format!("{} ({})", agent.name, agent.id))
            .collect::<Vec<_>>()
            .join(", ");

        let child_agent = if let Some(child_agent_name) = params["child_agent_name"].as_str() {
            self.child_agents
                .iter()
                .find(|agent| agent.name == child_agent_name)
                .cloned()
                .ok_or_else(|| {
                    ToolError::InvalidParams(format!(
                        "child_agent_name '{}' is not available to the current agent. Available child agents: {}",
                        child_agent_name, available_child_agents
                    ))
                })?
        } else if let Some(child_agent_id) = params["child_agent_id"].as_str() {
            self.child_agents
                .iter()
                .find(|agent| agent.id == child_agent_id)
                .cloned()
                .ok_or_else(|| {
                    ToolError::InvalidParams(format!(
                        "child_agent_id '{}' is not available to the current agent. Available child agents: {}",
                        child_agent_id, available_child_agents
                    ))
                })?
        } else {
            return Err(ToolError::InvalidParams(format!(
                "Either child_agent_name or child_agent_id is required. Available child agents: {}",
                available_child_agents
            )));
        };
        if child_agent.sub_agent_role.as_deref()
            == Some(crate::db::agent::SUB_AGENT_ROLE_FINAL_REVIEWER)
        {
            return Err(ToolError::InvalidParams(
                "Final reviewer agents are reserved for the runtime final review gate".to_string(),
            ));
        }

        // Use TSID for unique time-sorted IDs
        let task_id = format!(
            "subagent_{}",
            self.tsid_generator
                .generate()
                .map_err(|e| ToolError::ExecutionFailed(
                    crate::error_diagnostics::FailureMessage::leaf(e)
                ))?
        );

        let sub_executor = self
            .executor_factory
            .create_executor(
                &child_agent.id,
                &task_id,
                prompt,
                &child_agent.name,
                self.parent_session_id.as_deref(),
            )
            .await
            .map_err(|e| {
                ToolError::ExecutionFailed(
                    crate::error_diagnostics::FailureMessage::leaf(format!(
                        "Failed to create sub-executor: {}",
                        e
                    ))
                    .with_origin(crate::error_diagnostics::ErrorOrigin::from_error(&e)),
                )
            })?;

        {
            let mut guard = sub_executor.lock().await;
            if let Err(error) = guard.init().await {
                self.executor_factory
                    .cleanup_session(&task_id, "task_tool.init_failed")
                    .await;
                return Err(ToolError::ExecutionFailed(
                    crate::error_diagnostics::FailureMessage::leaf(format!(
                        "Sub-agent init failed: {}",
                        error
                    ))
                    .with_origin(crate::error_diagnostics::ErrorOrigin::from_error(&error)),
                ));
            }
        }

        if execution_mode == "background" {
            let child_agent_name = child_agent.name.clone();
            let delegated_task = prompt.to_string();
            if let Some(parent_session_id) = self.parent_session_id.as_ref() {
                if let Err(e) = append_sub_agent_event(
                    &self.main_store,
                    WorkflowEvent::sub_agent_started(
                        parent_session_id.clone(),
                        task_id.clone(),
                        "background".to_string(),
                    ),
                ) {
                    log::warn!(
                        "[Workflow][session={}][parent={}][phase=sub_agent_start] Failed to persist background sub-agent event: {}",
                        task_id,
                        parent_session_id,
                        e
                    );
                }
            }
            let exec_clone = sub_executor.clone();
            let task_id_clone = task_id.clone();
            let owner_session_id = self.parent_session_id.clone();
            let main_store = self.main_store.clone();
            let expected_parent_segment_id = owner_session_id.as_deref().and_then(|session_id| {
                main_store
                    .get_execution_context(session_id)
                    .ok()
                    .flatten()
                    .map(|context| context.current_segment_id)
            });
            let gateway = self.gateway.clone();
            let executor_factory = self.executor_factory.clone();
            BACKGROUND_TASKS.insert(
                task_id.clone(),
                BackgroundTask::SubAgent {
                    owner_session_id: self.parent_session_id.clone(),
                    executor: sub_executor,
                    lifecycle_factory: Some(executor_factory.clone()),
                    output_accessible: true,
                },
            );

            tokio::spawn(async move {
                let (result, final_state, messages, session_id) = {
                    let mut guard = exec_clone.lock().await;
                    let result = guard.run_loop().await;
                    let final_state = guard.state();
                    let messages = guard.messages();
                    let session_id = guard.session_id();
                    (result, final_state, messages, session_id)
                };
                if let Err(error) = &result {
                    log::error!("Background task {} failed: {}", session_id, error);
                }
                let completion_result = match build_terminal_sub_agent_result_async(
                    main_store.clone(),
                    task_id_clone.clone(),
                    final_state,
                    result,
                    messages,
                )
                .await
                {
                    Ok(result) => result,
                    Err(error) => {
                        log::error!(
                            "[Workflow][session={}][phase=sub_agent_completion] Background usage finalization failed; terminal result will not be projected: {}",
                            task_id_clone,
                            error
                        );
                        recover_terminal_sub_agent_finalization(&main_store, &task_id_clone).await;
                        return;
                    }
                };
                let output = render_task_output(&completion_result);
                remember_completed_task(
                    task_id_clone.clone(),
                    owner_session_id.clone(),
                    output,
                    true,
                );
                if let Some(parent_session_id) = owner_session_id.clone() {
                    let completion = build_sub_agent_completion(
                        &parent_session_id,
                        &task_id_clone,
                        &completion_result,
                    );
                    let projected = match persist_sub_agent_completion(
                        &main_store,
                        expected_parent_segment_id,
                        completion,
                    ) {
                        Ok(projected) => projected,
                        Err(error) => {
                            log::error!(
                                "[Workflow][session={}][parent={}][phase=sub_agent_completion] Durable background completion projection failed; terminal result will not be published: {}",
                                task_id_clone,
                                parent_session_id,
                                error
                            );
                            recover_terminal_sub_agent_finalization(&main_store, &task_id_clone)
                                .await;
                            return;
                        }
                    };
                    if !projected {
                        cleanup_registered_sub_agent(
                            &task_id_clone,
                            "background_sub_agent.completion_not_projected",
                        )
                        .await;
                        return;
                    }
                    if let Err(error) = persist_background_completion_projection(
                        &main_store,
                        &parent_session_id,
                        &task_id_clone,
                        &completion_result,
                    ) {
                        log::error!(
                            "[Workflow][session={}][parent={}][phase=sub_agent_completion] Durable background observation failed; terminal result will not be published: {}",
                            task_id_clone,
                            parent_session_id,
                            error
                        );
                        recover_terminal_sub_agent_finalization(&main_store, &task_id_clone).await;
                        return;
                    }
                    let terminal_status = completion_result
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("completed");
                    let (runtime_state, workflow_state, is_error) = match terminal_status {
                        "failed" => (
                            RuntimeState::Failed,
                            crate::workflow::react::types::WorkflowState::Error,
                            true,
                        ),
                        "cancelled" | "interrupted" => (
                            RuntimeState::Cancelled,
                            crate::workflow::react::types::WorkflowState::Cancelled,
                            true,
                        ),
                        _ => (
                            RuntimeState::Completed,
                            crate::workflow::react::types::WorkflowState::Completed,
                            false,
                        ),
                    };
                    if let Err(e) = gateway
                        .send(
                            &parent_session_id,
                            crate::workflow::react::types::GatewayPayload::SubAgentProgress {
                                sub_agent_id: task_id_clone.clone(),
                                parent_session_id: parent_session_id.clone(),
                                status: runtime_state,
                                workflow_state,
                                wait_reason: None,
                                agent_name: Some(child_agent_name.clone()),
                                task: Some(delegated_task.clone()),
                                title: Some(child_agent_name.clone()),
                                summary: completion_result
                                    .get("summary")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                                result: Some(completion_result.clone()),
                                tool_calls_count: completion_result
                                    .get("tool_calls_count")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0)
                                    as usize,
                                current_context_tokens: completion_result["current_context_tokens"]
                                    .as_u64().and_then(|tokens| usize::try_from(tokens).ok()),
                                max_context_tokens: completion_result["max_context_tokens"]
                                    .as_u64().and_then(|tokens| usize::try_from(tokens).ok()),
                                is_error,
                                updated_at_ms: chrono::Utc::now().timestamp_millis(),
                            },
                        )
                        .await
                    {
                        log::warn!(
                            "[Workflow][session={}][parent={}][phase=sub_agent_completion] Failed to send background completion progress: {}",
                            task_id_clone,
                            parent_session_id,
                            e
                        );
                    }
                    if !has_pending_task_output_wait(&task_id_clone) {
                        let _ = gateway
                            .send(
                                &parent_session_id,
                                crate::workflow::react::types::GatewayPayload::Notification {
                                    message: format!(
                                        "Sub-agent {} has completed. If you have not already retrieved the result, use sub_agent_output with task_id {}. If you already received it, do not call sub_agent_output again.",
                                        task_id_clone, task_id_clone
                                    ),
                                    category: Some("info".to_string()),
                                    code: None,
                                },
                            )
                            .await;
                    }
                }
                executor_factory
                    .cleanup_session(&task_id_clone, "background_sub_agent.terminal_cleanup")
                    .await;
            });

            return Ok(ToolCallResult::success(Some(json!({
                "task_id": task_id,
                "status": "Running",
                "agent_name": child_agent.name,
                "task": prompt,
                "message": format!("Sub-agent '{}' has been started in the background. Use 'sub_agent_output' with the task_id to retrieve results later.", description)
            }).to_string()), Some(json!({
                "task_id": task_id,
                "status": "running",
                "agent_name": child_agent.name,
                "task": prompt,
                "mode": "background"
            }))));
        }

        let parent_id = self.parent_session_id.as_ref().ok_or_else(|| {
            ToolError::ExecutionFailed(
                "sub_agent_run execution_mode='call' requires an active parent session".into(),
            )
        })?;

        get_sub_agent_registry().register_sub_agent(task_id.clone(), parent_id.clone());
        if let Err(e) = append_sub_agent_event(
            &self.main_store,
            WorkflowEvent::sub_agent_started(
                parent_id.clone(),
                task_id.clone(),
                "call".to_string(),
            ),
        ) {
            log::warn!(
                "[Workflow][session={}][parent={}][phase=sub_agent_start] Failed to persist sub-agent event: {}",
                task_id,
                parent_id,
                e
            );
        }

        let exec_clone = sub_executor.clone();
        BACKGROUND_TASKS.insert(
            task_id.clone(),
            BackgroundTask::SubAgent {
                owner_session_id: Some(parent_id.clone()),
                executor: sub_executor,
                lifecycle_factory: Some(self.executor_factory.clone()),
                output_accessible: false,
            },
        );

        let parent_id = parent_id.clone();
        let task_id_clone = task_id.clone();
        let executor_factory_for_cleanup = self.executor_factory.clone();
        let main_store = self.main_store.clone();
        let expected_parent_segment_id = main_store
            .get_execution_context(&parent_id)
            .ok()
            .flatten()
            .map(|context| context.current_segment_id);
        tokio::spawn(async move {
            let (result, final_state, messages) = {
                let mut guard = exec_clone.lock().await;
                let result = guard.run_loop().await;
                let final_state = guard.state();
                let messages = guard.messages();
                (result, final_state, messages)
            };
            let completion_result = match build_terminal_sub_agent_result_async(
                main_store.clone(),
                task_id_clone.clone(),
                final_state.clone(),
                result,
                messages,
            )
            .await
            {
                Ok(result) => result,
                Err(error) => {
                    log::error!(
                        "[Workflow][session={}][parent={}][phase=sub_agent_completion] Usage finalization failed; terminal result will not be projected: {}",
                        task_id_clone,
                        parent_id,
                        error
                    );
                    recover_terminal_sub_agent_finalization(&main_store, &task_id_clone).await;
                    return;
                }
            };

            let completion_status = completion_result
                .get("status")
                .and_then(|value| value.as_str())
                .unwrap_or("completed")
                .to_string();
            let completion =
                build_sub_agent_completion(&parent_id, &task_id_clone, &completion_result);
            let projected = match persist_sub_agent_completion(
                &main_store,
                expected_parent_segment_id,
                completion,
            ) {
                Ok(projected) => projected,
                Err(error) => {
                    log::error!(
                        "[Workflow][session={}][parent={}][phase=sub_agent_completion] Durable sub-agent completion projection failed; terminal result will not be signaled: {}",
                        task_id_clone,
                        parent_id,
                        error
                    );
                    recover_terminal_sub_agent_finalization(&main_store, &task_id_clone).await;
                    return;
                }
            };
            if !projected {
                cleanup_registered_sub_agent(
                    &task_id_clone,
                    "task_tool.call.completion_not_projected",
                )
                .await;
                return;
            }

            if let Err(error) = append_sub_agent_event(
                &main_store,
                WorkflowEvent::sub_agent_completed(
                    parent_id.clone(),
                    task_id_clone.clone(),
                    completion_status,
                    completion_result.clone(),
                ),
            ) {
                log::error!(
                    "[Workflow][session={}][parent={}][phase=sub_agent_completion] Durable sub-agent completion event failed; terminal result will not be signaled: {}",
                    task_id_clone,
                    parent_id,
                    error
                );
                recover_terminal_sub_agent_finalization(&main_store, &task_id_clone).await;
                return;
            }

            if let Err(e) =
                crate::workflow::react::manager::WorkflowManager::send_signal_to_session(
                    &parent_id,
                    json!({
                        "type": "sub_agent_complete",
                        "sub_agent_id": task_id_clone,
                        "result": completion_result
                    })
                    .to_string(),
                )
                .await
            {
                log::warn!(
                    "[Workflow][session={}][parent={}][phase=sub_agent_completion] Live signal delivery failed; durable completion will be replayed on recovery: {}",
                    task_id_clone,
                    parent_id,
                    e
                );
            }

            executor_factory_for_cleanup
                .cleanup_session(&task_id_clone, "call_sub_agent.terminal_cleanup")
                .await;
        });

        Ok(ToolCallResult::success(Some(json!({
            "status": "waiting",
            "task_id": task_id,
            "agent_name": child_agent.name,
            "task": prompt,
            "message": format!("Task '{}' has been spawned. Parent workflow will wait for completion.", description)
        }).to_string()), Some(json!({
            "status": "waiting",
            "task_id": task_id,
            "agent_name": child_agent.name,
            "task": prompt,
            "mode": "call"
        }))))
    }
}

/// Tool to retrieve results from background tasks (Full Spec Clone)
pub struct TaskOutputTool {
    session_id: String,
    main_store: Arc<MainStore>,
}

impl TaskOutputTool {
    pub fn new(session_id: String, main_store: Arc<MainStore>) -> Self {
        Self {
            session_id,
            main_store,
        }
    }
}

#[async_trait]
impl ToolDefinition for TaskOutputTool {
    fn name(&self) -> &str {
        crate::tools::TOOL_SUB_AGENT_OUTPUT
    }

    fn description(&self) -> &str {
        "- Retrieves output from a running or completed sub-agent\n\
        - Takes a task_id parameter identifying the sub-agent\n\
        - Background sub-agents can be checked while running; call-mode sub-agents normally deliver results automatically, but this tool can return the already-delivered result again if needed\n\
        - Returns the latest sub-agent output along with status information\n\
        - Waits for a terminal result by default, so the parent receives one usable tool output before deciding the next step\n\
        - Omit timeout or set it to 0 to wait for the terminal result; a positive integer limits only this call's wait in seconds and never stops the sub-agent\n\
        - Set wait_until_complete=false only for an explicit non-blocking status check while other useful parent work remains; do not poll repeatedly."
    }

    fn category(&self) -> ToolCategory {
        ToolCategory::System
    }

    fn scope(&self) -> crate::tools::ToolScope {
        crate::tools::ToolScope::Workflow
    }

    fn tool_calling_spec(&self) -> MCPToolDeclaration {
        MCPToolDeclaration {
            name: self.name().to_string(),
            description: self.description().to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "The sub-agent ID to get output from" },
                    "wait_until_complete": {
                        "type": "boolean",
                        "default": true,
                        "description": "When omitted or true, wait until the sub-agent reaches a terminal state (subject to timeout). Set false only for an explicit non-blocking status check while other useful parent work remains; timeout has no effect in that mode."
                    },
                    "timeout": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                        "description": "Maximum seconds to wait in this call. Omit or set 0 to wait for the terminal result without a time limit. A positive value returns structured running status, current state when available, and timed_out=true if unfinished; it does not cancel or remove the sub-agent."
                    }
                },
                "required": ["task_id"]
            }),
            output_schema: None,
            disabled: false,
            scope: Some(self.scope()),
        }
    }

    async fn call(&self, params: Value) -> NativeToolResult {
        struct TaskOutputWaitGuard<'a> {
            task_id: &'a str,
        }

        impl Drop for TaskOutputWaitGuard<'_> {
            fn drop(&mut self) {
                unregister_task_output_wait(self.task_id);
            }
        }

        let task_id = params["task_id"]
            .as_str()
            .ok_or(ToolError::InvalidParams("task_id required".into()))?;
        let wait_until_complete = params["wait_until_complete"].as_bool().unwrap_or(true);
        let timeout_secs = match params.get("timeout") {
            None => 0,
            Some(value) => value.as_u64().ok_or_else(|| {
                ToolError::InvalidParams("timeout must be a non-negative integer in seconds".into())
            })?,
        };
        validate_task_access(&self.session_id, task_id)?;
        let wait_started = tokio::time::Instant::now();
        let wait_limit = std::time::Duration::from_secs(timeout_secs);

        if wait_until_complete {
            register_task_output_wait(task_id);
            let _wait_guard = TaskOutputWaitGuard { task_id };
            loop {
                if let Some(snapshot) = COMPLETED_BACKGROUND_TASKS.get(task_id) {
                    let output = snapshot.output.clone();
                    drop(snapshot);
                    mark_completed_task_consumed(task_id);
                    let _ = sync_sub_agent_completion_consumed(
                        &self.main_store,
                        &self.session_id,
                        task_id,
                    );
                    return Ok(ToolCallResult::success(Some(output), None));
                }

                let Some(task) = BACKGROUND_TASKS.get(task_id) else {
                    break;
                };
                let output_accessible = task.output_accessible();
                drop(task);

                if let Ok(Some(completion)) =
                    find_durable_sub_agent_completion(&self.main_store, &self.session_id, task_id)
                {
                    let delivered = completion
                        .result
                        .as_deref()
                        .or(completion.summary.as_deref())
                        .or(completion.error.as_deref())
                        .unwrap_or("Sub-agent completed")
                        .to_string();
                    let _ = sync_sub_agent_completion_consumed(
                        &self.main_store,
                        &self.session_id,
                        task_id,
                    );
                    mark_completed_task_consumed(task_id);
                    let content = if output_accessible {
                        delivered
                    } else {
                        render_call_mode_sub_agent_tool_result(
                            task_id,
                            &completion.status,
                            None,
                            &delivered,
                            None,
                            false,
                        )
                    };
                    return Ok(ToolCallResult::success(Some(content), None));
                }

                if timeout_secs > 0 && wait_started.elapsed() >= wait_limit {
                    // The executor may hold its lock for the whole run. Never let a
                    // status read extend this call's wait or interfere with execution.
                    let current_state = BACKGROUND_TASKS.get(task_id).and_then(|task| {
                        let BackgroundTask::SubAgent { executor, .. } = task.value();
                        executor.try_lock().ok().map(|guard| guard.state())
                    });
                    return Ok(ToolCallResult::success(
                        Some("Status: Running. This call's wait timed out; the sub-agent continues in the background. Do not poll repeatedly; continue other work or wait for the completion event.".to_string()),
                        Some(json!({
                            "task_id": task_id,
                            "status": "running",
                            "current_state": current_state,
                            "timed_out": true
                        })),
                    ));
                }

                let poll_interval = std::time::Duration::from_millis(50);
                let sleep_duration = if timeout_secs > 0 {
                    poll_interval.min(wait_limit.saturating_sub(wait_started.elapsed()))
                } else {
                    poll_interval
                };
                tokio::time::sleep(sleep_duration).await;
            }
        }

        if let Some(task) = BACKGROUND_TASKS.get(task_id) {
            let executor = match task.value() {
                BackgroundTask::SubAgent { executor, .. } => executor.clone(),
            };
            drop(task);

            let Ok(guard) = executor.try_lock() else {
                let result = "Status: Running. The sub-agent is currently executing.".to_string();
                TASK_OUTPUT_THROTTLE.insert(
                    task_id.to_string(),
                    (chrono::Utc::now().timestamp_millis(), result.clone()),
                );
                return Ok(ToolCallResult::success(
                    Some(format!(
                        "{}\n<SYSTEM_REMINDER>This was a non-blocking status check. The sub-agent is still running; do not poll it repeatedly. Continue other work or wait for the completion event.</SYSTEM_REMINDER>",
                        result
                    )),
                    None,
                ));
            };

            let state = guard.state();
            let is_terminal = matches!(
                state,
                crate::workflow::react::types::WorkflowState::Completed
                    | crate::workflow::react::types::WorkflowState::Error
                    | crate::workflow::react::types::WorkflowState::Cancelled
            );
            if !is_terminal {
                let now = chrono::Utc::now().timestamp_millis();
                if let Some(cached) = TASK_OUTPUT_THROTTLE.get(task_id) {
                    if now - cached.0 < 15_000 {
                        return Ok(ToolCallResult::success(
                            Some(format!(
                                "{}\n<SYSTEM_REMINDER>This sub-agent is still running. Do not poll it repeatedly; continue other work or wait for the completion event.</SYSTEM_REMINDER>",
                                cached.1
                            )),
                            None,
                        ));
                    }
                }
            }

            let mut result = format!("Status: {:?}. ", state);
            if let Some(last_msg) = guard
                .messages()
                .iter()
                .rev()
                .find(|m| m.role == "assistant")
            {
                result.push_str("Latest Output: ");
                result.push_str(&last_msg.message);
            }
            if !is_terminal {
                TASK_OUTPUT_THROTTLE.insert(
                    task_id.to_string(),
                    (chrono::Utc::now().timestamp_millis(), result.clone()),
                );
            }
            return Ok(ToolCallResult::success(Some(result), None));
        }

        if let Some(snapshot) = COMPLETED_BACKGROUND_TASKS.get(task_id) {
            let output = snapshot.output.clone();
            drop(snapshot);
            mark_completed_task_consumed(task_id);
            let _ = sync_sub_agent_completion_consumed(&self.main_store, &self.session_id, task_id);
            return Ok(ToolCallResult::success(Some(output), None));
        }

        if let Ok(Some(completion)) =
            find_durable_sub_agent_completion(&self.main_store, &self.session_id, task_id)
        {
            let delivered = completion
                .result
                .as_deref()
                .or(completion.summary.as_deref())
                .or(completion.error.as_deref())
                .unwrap_or("Sub-agent completed")
                .to_string();
            let _ = sync_sub_agent_completion_consumed(&self.main_store, &self.session_id, task_id);
            mark_completed_task_consumed(task_id);
            return Ok(ToolCallResult::success(
                Some(render_call_mode_sub_agent_tool_result(
                    task_id,
                    &completion.status,
                    None,
                    &delivered,
                    None,
                    false,
                )),
                Some(json!({
                    "task_id": task_id,
                    "status": completion.status,
                    "result": delivered,
                    "mode": "call",
                    "already_delivered": true
                })),
            ));
        }

        if let Ok(Some(output)) =
            find_durable_completed_child_output(&self.main_store, &self.session_id, task_id)
        {
            return Ok(ToolCallResult::success(
                Some(output.clone()),
                Some(json!({
                    "task_id": task_id,
                    "status": "completed",
                    "result": output,
                    "mode": "background",
                    "recovered_from_child_workflow": true
                })),
            ));
        }

        let available_tasks = format_available_task_ids_for_owner(&self.session_id);
        Err(ToolError::ExecutionFailed(format!(
            "Sub-agent {} not found in active, completed, or durable sub-agent records for this session.\n<SYSTEM_REMINDER>sub_agent_output retrieves accessible background sub-agent outputs and can re-read durable call-mode completions only when they exist for this parent session. If this task was launched with execution_mode='call', its result is normally delivered directly to the parent workflow as a sub-agent completion observation. Use any delivered observation you already have; otherwise continue without polling this task_id. {} Do not use sub_agent_output as a generic final-answer tool or with a main session ID.</SYSTEM_REMINDER>",
            task_id,
            available_tasks
        ).into()))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_sub_agent_completion, build_terminal_sub_agent_result, cleanup_sub_agent_runtime,
        clear_completed_background_tasks_for_owner, get_sub_agent_registry,
        persist_background_completion_projection, persist_sub_agent_completion,
        remember_completed_task, stop_background_task, BackgroundTask, CompletedTaskSnapshot,
        DefaultSubAgentFactory, SubAgentFactory, TaskOutputTool, TaskTool, BACKGROUND_TASKS,
        COMPLETED_BACKGROUND_TASKS, TASK_OUTPUT_THROTTLE,
    };
    use crate::ai::interaction::chat_completion::ChatState;
    use crate::db::{AgentConfig, MainStore, WorkflowMessage};
    use crate::libs::tsid::TsidGenerator;
    use crate::libs::window_channels::WindowChannels;
    use crate::tools::{ToolDefinition, ToolError};
    use crate::workflow::react::engine::ReActExecutor;
    use crate::workflow::react::error::WorkflowEngineError;
    use crate::workflow::react::gateway::Gateway;
    use crate::workflow::react::manager::{ManagedSessionStatus, WorkflowManager};
    use crate::workflow::react::types::{
        ExecutionContext, GatewayPayload, RuntimeState, StepType, SubAgentCompletion, WorkflowState,
    };
    use async_trait::async_trait;
    use serde_json::{json, Value};
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::Arc;
    use tokio::sync::{mpsc, Mutex};

    struct NoopGateway;

    struct RecordingGateway {
        input_sessions: Arc<Mutex<std::collections::HashSet<String>>>,
    }

    #[async_trait]
    impl Gateway for RecordingGateway {
        async fn send(
            &self,
            _session_id: &str,
            _payload: GatewayPayload,
        ) -> Result<(), WorkflowEngineError> {
            Ok(())
        }

        async fn register_session_input(
            &self,
            session_id: String,
            _tx: mpsc::Sender<String>,
        ) -> Result<(), WorkflowEngineError> {
            self.input_sessions.lock().await.insert(session_id);
            Ok(())
        }

        async fn unregister_session_input(&self, session_id: &str) {
            self.input_sessions.lock().await.remove(session_id);
        }

        async fn inject_input(
            &self,
            _session_id: &str,
            _input: String,
        ) -> Result<(), WorkflowEngineError> {
            Ok(())
        }
    }

    #[async_trait]
    impl Gateway for NoopGateway {
        async fn send(
            &self,
            _session_id: &str,
            _payload: GatewayPayload,
        ) -> Result<(), WorkflowEngineError> {
            Ok(())
        }

        async fn inject_input(
            &self,
            _session_id: &str,
            _input: String,
        ) -> Result<(), WorkflowEngineError> {
            Ok(())
        }
    }

    struct DiagnosticMockExecutor {
        session_id: String,
        state: WorkflowState,
        messages: Vec<WorkflowMessage>,
    }

    impl DiagnosticMockExecutor {
        fn new(session_id: String) -> Self {
            Self {
                session_id: session_id.clone(),
                state: WorkflowState::Pending,
                messages: vec![WorkflowMessage {
                    id: None,
                    session_id,
                    role: "assistant".to_string(),
                    message: "mock Code Browse scan completed".to_string(),
                    reasoning: None,
                    message_kind: "message".to_string(),
                    message_subtype: None,
                    segment_id: 1,
                    source_event_type: None,
                    metadata: None,
                    attached_context: None,
                    step_type: None,
                    step_index: 0,
                    is_error: false,
                    error_type: None,
                    created_at: None,
                }],
            }
        }
    }

    #[async_trait]
    impl ReActExecutor for DiagnosticMockExecutor {
        async fn init(&mut self) -> Result<(), WorkflowEngineError> {
            Ok(())
        }

        async fn run_loop(&mut self) -> Result<(), WorkflowEngineError> {
            self.state = WorkflowState::Completed;
            Ok(())
        }

        async fn begin_new_context_segment(&mut self) -> Result<(), WorkflowEngineError> {
            Ok(())
        }

        async fn begin_manual_clear_context_segment(&mut self) -> Result<(), WorkflowEngineError> {
            Ok(())
        }

        async fn prepare_completed_resume(&mut self) -> Result<(), WorkflowEngineError> {
            self.state = WorkflowState::Thinking;
            Ok(())
        }

        async fn add_message_and_notify(
            &mut self,
            _role: String,
            _content: String,
            _attached_context: Option<String>,
            _reasoning: Option<String>,
            _step_type: Option<StepType>,
            _is_error: bool,
            _error_type: Option<String>,
            _metadata: Option<serde_json::Value>,
        ) -> Result<bool, WorkflowEngineError> {
            Ok(true)
        }

        fn session_id(&self) -> String {
            self.session_id.clone()
        }

        fn state(&self) -> WorkflowState {
            self.state.clone()
        }

        fn set_state(&mut self, state: WorkflowState) {
            self.state = state;
        }

        fn attach_signal_rx(&mut self, _signal_rx: tokio::sync::mpsc::Receiver<String>) {}

        fn messages(&self) -> Vec<WorkflowMessage> {
            self.messages.clone()
        }
    }

    #[derive(Default)]
    struct CapturedSubAgentCall {
        agent_id: String,
        session_id: String,
        task: String,
        subagent_type: String,
        parent_session_id: Option<String>,
    }

    struct DiagnosticMockFactory {
        captured: Arc<Mutex<Option<CapturedSubAgentCall>>>,
    }

    #[async_trait]
    impl SubAgentFactory for DiagnosticMockFactory {
        async fn create_executor(
            &self,
            agent_id: &str,
            session_id: &str,
            task: &str,
            subagent_type: &str,
            parent_session_id: Option<&str>,
        ) -> Result<Arc<Mutex<dyn ReActExecutor>>, WorkflowEngineError> {
            *self.captured.lock().await = Some(CapturedSubAgentCall {
                agent_id: agent_id.to_string(),
                session_id: session_id.to_string(),
                task: task.to_string(),
                subagent_type: subagent_type.to_string(),
                parent_session_id: parent_session_id.map(str::to_string),
            });

            Ok(Arc::new(Mutex::new(DiagnosticMockExecutor::new(
                session_id.to_string(),
            ))))
        }
    }

    fn test_store() -> (tempfile::TempDir, Arc<MainStore>) {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let db_path = dir.path().join("orchestrator_diagnostic_test.db");
        let store = MainStore::new(&db_path).expect("failed to create MainStore");
        (dir, Arc::new(store))
    }

    #[test]
    fn clearing_completed_tasks_removes_only_matching_owner() {
        let owner_task = "subagent_completed_owner";
        let other_task = "subagent_completed_other";
        remember_completed_task(
            owner_task.to_string(),
            Some("owner-session".to_string()),
            "owner output".to_string(),
            true,
        );
        remember_completed_task(
            other_task.to_string(),
            Some("other-session".to_string()),
            "other output".to_string(),
            true,
        );

        clear_completed_background_tasks_for_owner("owner-session");

        assert!(!COMPLETED_BACKGROUND_TASKS.contains_key(owner_task));
        assert!(COMPLETED_BACKGROUND_TASKS.contains_key(other_task));
        COMPLETED_BACKGROUND_TASKS.remove(other_task);
    }

    #[test]
    fn completion_from_cleared_parent_segment_is_not_projected() {
        let (_dir, store) = test_store();
        let mut context = ExecutionContext::new("parent-session".to_string());
        context.current_segment_id = 2;
        store
            .upsert_execution_context(&context)
            .expect("failed to persist parent context");
        let completion = SubAgentCompletion {
            sub_agent_id: "old-child".to_string(),
            parent_session_id: "parent-session".to_string(),
            status: "completed".to_string(),
            result: Some("done".to_string()),
            summary: Some("done".to_string()),
            error: None,
            tool_calls_count: 0,
            usage_summary: None,
            completed_at_ms: 1,
            consumed: false,
            user_error: None,
        };

        let projected = persist_sub_agent_completion(&store, Some(1), completion)
            .expect("stale completion check should succeed");

        assert!(!projected);
        let persisted = store
            .get_execution_context("parent-session")
            .expect("failed to load parent context")
            .expect("parent context should exist");
        assert!(persisted.pending_sub_agent_completions.is_empty());
        assert!(persisted.sub_agent_sessions.is_empty());
    }

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .find(|dir| dir.file_name() == Some(std::ffi::OsStr::new("src-tauri")))
            .expect("crate manifest must live under src-tauri")
            .parent()
            .expect("src-tauri should have a parent repo directory")
            .to_path_buf()
    }

    #[test]
    fn sub_agent_usage_all_normal_terminal_outcomes_are_partial_without_attribution() {
        let (_dir, store) = test_store();
        let agent = crate::db::Agent::new(
            "usage-agent".to_string(),
            "Usage Agent".to_string(),
            None,
            Some("primary".to_string()),
            None,
            "Usage test prompt".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(false),
            None,
            Some(false),
            None,
            None,
            Some(false),
            Some(false),
            None,
        );
        store.add_agent(&agent).expect("failed to add agent");
        store
            .create_workflow("usage-parent", "parent", &agent.id, None, None)
            .expect("failed to create parent workflow");
        for (suffix, final_state, run_result, expected_status) in [
            ("completed", WorkflowState::Completed, Ok(()), "completed"),
            (
                "failed",
                WorkflowState::Error,
                Err(WorkflowEngineError::General("provider failed".to_string())),
                "failed",
            ),
            (
                "cancelled",
                WorkflowState::Cancelled,
                Err(WorkflowEngineError::Cancelled("user stopped".to_string())),
                "cancelled",
            ),
        ] {
            let child_id = format!("usage-child-{suffix}");
            store
                .create_workflow(&child_id, "child", &agent.id, None, Some("usage-parent"))
                .expect("failed to create child workflow");

            let result = build_terminal_sub_agent_result(
                store.as_ref(),
                &child_id,
                final_state,
                &run_result,
                &[],
            )
            .expect("terminal child usage finalization must succeed");

            assert_eq!(result["status"], expected_status);
            assert_eq!(result["usage_summary"]["terminal_status"], expected_status);
            assert_eq!(result["usage_summary"]["is_partial"], true);
            let summary = store
                .load_workflow_task_usage(&child_id, &format!("{child_id}:task:1"))
                .expect("failed to load child usage summary")
                .expect("child usage summary should be durable");
            assert!(summary.is_partial);
            assert_eq!(summary.terminal_status, expected_status);
        }
    }

    #[test]
    fn sub_agent_billing_failure_is_structured_without_failing_parent() {
        let (_dir, store) = test_store();
        let agent = crate::db::Agent::new(
            "billing-agent".to_string(),
            "Billing Agent".to_string(),
            None,
            Some("primary".to_string()),
            None,
            "Billing test prompt".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(false),
            None,
            Some(false),
            None,
            None,
            Some(false),
            Some(false),
            None,
        );
        store.add_agent(&agent).expect("failed to add agent");
        store
            .create_workflow("billing-parent", "parent", &agent.id, None, None)
            .expect("failed to create parent workflow");
        store
            .create_workflow(
                "billing-child",
                "child",
                &agent.id,
                None,
                Some("billing-parent"),
            )
            .expect("failed to create child workflow");

        let mut context = crate::workflow::react::types::ExecutionContext::new("billing-child".to_owned());
        context.current_context_tokens = Some(50);
        context.max_context_tokens = Some(200);
        store.upsert_execution_context(&context).expect("persist child context");

        let result = build_terminal_sub_agent_result(
            store.as_ref(),
            "billing-child",
            WorkflowState::Error,
            &Err(WorkflowEngineError::Ai(
                crate::ai::error::AiError::RawApiRequestFailed {
                    status_code: 402,
                    provider: "provider".to_string(),
                    details: "insufficient balance".to_string(),
                },
            )),
            &[],
        )
        .expect("terminal child result must be built");

        assert_eq!(result["status"], "failed");
        assert_eq!(result["error_type"], "llm_billing");
        assert_eq!(result["current_context_tokens"], 50);
        assert_eq!(result["max_context_tokens"], 200);
        assert_eq!(result["error_metadata"]["upstream_status_code"], 402);
        assert_eq!(result["error_metadata"]["provider"], "provider");
        assert_eq!(
            store
                .get_workflow("billing-parent")
                .expect("failed to read parent workflow")
                .expect("parent workflow should exist")
                .status,
            "pending"
        );
    }

    #[test]
    fn sub_agent_failure_completion_keeps_legacy_signal_and_carries_ui_user_error() {
        let failure = json!({
            "status": "failed",
            "task_id": "child-1",
            "error": "legacy failure display",
            "error_type": "upstream_server",
            "error_metadata": {
                "error_type": "upstream_server",
                "user_error": {
                    "schema_version": 1,
                    "message": "overloaded",
                    "upstream_status": 503
                }
            },
            "tool_calls_count": 2
        });

        let completion = build_sub_agent_completion("parent-1", "child-1", &failure);

        assert_eq!(completion.error.as_deref(), Some("legacy failure display"));
        assert_eq!(
            completion
                .ui_user_error()
                .map(|error| error.message.as_str()),
            Some("overloaded")
        );
        let signal = completion.to_signal_result();
        assert_eq!(signal["error"], "legacy failure display");
        assert_eq!(signal["status"], "failed");
        assert!(signal.get("user_error").is_none());
        assert!(signal.get("error_metadata").is_none());

        let success = json!({
            "status": "completed",
            "task_id": "child-2",
            "result": "done",
            "summary": "done",
            "tool_calls_count": 1
        });
        let completion = build_sub_agent_completion("parent-1", "child-2", &success);
        assert!(completion.ui_user_error().is_none());
        assert_eq!(completion.result.as_deref(), Some("done"));
    }

    #[test]
    fn background_completion_projection_is_hidden_and_structured() {
        let (_dir, store) = test_store();
        let agent = crate::db::Agent::new(
            "projection-agent".to_string(),
            "Projection Agent".to_string(),
            None,
            Some("primary".to_string()),
            None,
            "Projection test prompt".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(false),
            None,
            Some(false),
            None,
            None,
            Some(false),
            Some(false),
            None,
        );
        {
            let store_guard = store.as_ref();
            store_guard.add_agent(&agent).expect("failed to add agent");
            store_guard
                .create_workflow("projection-parent", "test", &agent.id, None, None)
                .expect("failed to create workflow");
        }

        persist_background_completion_projection(
            &store,
            "projection-parent",
            "subagent_projection_1",
            &json!({
                "status": "completed",
                "result": "projected result",
                "summary": "projected summary"
            }),
        )
        .expect("failed to persist background completion projection");

        let messages = store
            .get_workflow_snapshot("projection-parent")
            .expect("failed to load snapshot")
            .messages;
        let projection = messages.last().expect("expected projection message");
        let metadata = projection.metadata.as_ref().expect("expected metadata");
        assert_eq!(metadata["observation_type"], "sub_agent_completion");
        assert_eq!(metadata["llm_visibility"], "hide");
        assert_eq!(metadata["ui_visibility"], "hide");
        assert_eq!(metadata["execution_mode"], "background");
        assert_eq!(metadata["result"]["result"], "projected result");
    }

    #[test]
    fn task_tool_hides_runtime_reserved_final_reviewers() {
        let (_dir, store) = test_store();
        let factory: Arc<dyn SubAgentFactory> = Arc::new(DiagnosticMockFactory {
            captured: Arc::new(Mutex::new(None)),
        });
        let mut explorer = crate::db::Agent::new(
            "explorer".to_string(),
            "Explorer".to_string(),
            None,
            Some("child".to_string()),
            Some("parent".to_string()),
            "Explore".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(false),
            None,
            Some(false),
            None,
            None,
            Some(false),
            Some(false),
            None,
        );
        explorer.sub_agent_role = Some(crate::db::agent::SUB_AGENT_ROLE_EXPLORER.to_string());
        let mut reviewer = explorer.clone();
        reviewer.id = "reviewer".to_string();
        reviewer.name = "Final Reviewer".to_string();
        reviewer.sub_agent_role = Some(crate::db::agent::SUB_AGENT_ROLE_FINAL_REVIEWER.to_string());

        let tool = TaskTool::new(
            factory,
            store,
            Arc::new(NoopGateway),
            Arc::new(TsidGenerator::new(7).expect("failed to create tsid")),
        )
        .with_child_agents(vec![explorer, reviewer]);
        let declaration = tool.tool_calling_spec();

        assert_eq!(
            declaration.input_schema["properties"]["child_agent_id"]["enum"],
            json!(["explorer"])
        );
        assert_eq!(
            declaration.input_schema["properties"]["child_agent_name"]["enum"],
            json!(["Explorer"])
        );
        assert_eq!(
            declaration.input_schema["required"],
            json!(["description", "prompt", "execution_mode"])
        );
        assert!(
            declaration.input_schema["properties"]["execution_mode"]
                .get("default")
                .is_none(),
            "new delegations must choose an explicit execution mode"
        );
        assert!(!declaration.description.contains("Final Reviewer"));
    }

    #[tokio::test]
    async fn sub_agent_output_waits_by_default_for_final_result() {
        for timeout in [None, Some(0), Some(1)] {
            let task_id = "subagent_test_default_wait";
            COMPLETED_BACKGROUND_TASKS.remove(task_id);
            BACKGROUND_TASKS.remove(task_id);

            let executor: Arc<Mutex<dyn ReActExecutor>> =
                Arc::new(Mutex::new(DiagnosticMockExecutor::new(task_id.to_string())));
            BACKGROUND_TASKS.insert(
                task_id.to_string(),
                BackgroundTask::SubAgent {
                    owner_session_id: Some("session_a".to_string()),
                    executor: executor.clone(),
                    lifecycle_factory: None,
                    output_accessible: true,
                },
            );

            let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
            let task_id_for_completion = task_id.to_string();
            let completion = tokio::spawn(async move {
                let guard = executor.lock().await;
                let _ = locked_tx.send(());
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                drop(guard);
                remember_completed_task(
                    task_id_for_completion,
                    Some("session_a".to_string()),
                    "final child result",
                    true,
                );
            });
            locked_rx
                .await
                .expect("completion task should acquire the executor lock");

            let (_dir, store) = test_store();
            let tool = TaskOutputTool::new("session_a".to_string(), store);
            let mut params = json!({ "task_id": task_id });
            if let Some(timeout) = timeout {
                params["timeout"] = json!(timeout);
            }
            let result = tokio::time::timeout(std::time::Duration::from_secs(1), tool.call(params))
                .await
                .expect("default sub_agent_output should wait for the final result")
                .expect("default sub_agent_output should return the final result");

            assert_eq!(result.content.as_deref(), Some("final child result"));
            completion
                .await
                .expect("completion task should finish successfully");

            BACKGROUND_TASKS.remove(task_id);
            COMPLETED_BACKGROUND_TASKS.remove(task_id);
        }
    }

    #[tokio::test]
    async fn sub_agent_output_timeout_preserves_task_and_later_result() {
        for busy in [false, true] {
            let task_id = if busy {
                "subagent_test_timeout_busy"
            } else {
                "subagent_test_timeout_idle"
            };
            let executor: Arc<Mutex<dyn ReActExecutor>> =
                Arc::new(Mutex::new(DiagnosticMockExecutor::new(task_id.to_string())));
            let guard = if busy {
                Some(executor.lock().await)
            } else {
                None
            };
            BACKGROUND_TASKS.insert(
                task_id.to_string(),
                BackgroundTask::SubAgent {
                    owner_session_id: Some("session_a".to_string()),
                    executor: executor.clone(),
                    lifecycle_factory: None,
                    output_accessible: true,
                },
            );
            let (_dir, store) = test_store();
            let tool = TaskOutputTool::new("session_a".to_string(), store);
            let started = tokio::time::Instant::now();
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                tool.call(json!({ "task_id": task_id, "timeout": 1 })),
            )
            .await
            .expect("timeout must not wait for the executor lock")
            .expect("timeout should return a successful running result");
            assert!(started.elapsed() >= std::time::Duration::from_secs(1));
            let status = result
                .structured_content
                .expect("structured timeout result");
            assert_eq!(status["status"], "running");
            assert_eq!(status["timed_out"], true);
            assert_eq!(status["task_id"], task_id);
            assert_eq!(status["current_state"].is_null(), busy);
            assert!(BACKGROUND_TASKS.contains_key(task_id));
            assert!(!super::has_pending_task_output_wait(task_id));
            assert!(!TASK_OUTPUT_THROTTLE.contains_key(task_id));
            drop(guard);
            remember_completed_task(task_id, Some("session_a".to_string()), "later result", true);
            let completed = tool
                .call(json!({ "task_id": task_id, "timeout": 0 }))
                .await
                .expect("a timed-out task's result must remain retrievable");
            assert_eq!(completed.content.as_deref(), Some("later result"));
            BACKGROUND_TASKS.remove(task_id);
            COMPLETED_BACKGROUND_TASKS.remove(task_id);
        }
    }

    #[tokio::test]
    async fn sub_agent_output_timeout_schema_and_validation() {
        let (_dir, store) = test_store();
        let tool = TaskOutputTool::new("session_a".to_string(), store);
        let schema = tool.tool_calling_spec().input_schema;
        assert_eq!(schema["properties"]["timeout"]["type"], "integer");
        assert_eq!(schema["properties"]["timeout"]["minimum"], 0);
        assert_eq!(schema["required"], json!(["task_id"]));
        for invalid in [json!(-1), json!(0.5), json!("1"), json!(null), json!(true)] {
            let error = tool
                .call(json!({ "task_id": "subagent_invalid_timeout", "timeout": invalid }))
                .await
                .expect_err("invalid timeout must be rejected");
            assert!(matches!(error, ToolError::InvalidParams(_)));
        }
    }

    #[tokio::test]
    async fn sub_agent_output_nonblocking_does_not_wait_for_busy_executor() {
        let task_id = "subagent_test_busy_nonblocking";
        COMPLETED_BACKGROUND_TASKS.remove(task_id);
        BACKGROUND_TASKS.remove(task_id);
        TASK_OUTPUT_THROTTLE.remove(task_id);

        let executor: Arc<Mutex<dyn ReActExecutor>> =
            Arc::new(Mutex::new(DiagnosticMockExecutor::new(task_id.to_string())));
        let guard = executor.lock().await;
        BACKGROUND_TASKS.insert(
            task_id.to_string(),
            BackgroundTask::SubAgent {
                owner_session_id: Some("session_a".to_string()),
                executor: executor.clone(),
                lifecycle_factory: None,
                output_accessible: true,
            },
        );

        let (_dir, store) = test_store();
        let tool = TaskOutputTool::new("session_a".to_string(), store);
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            tool.call(json!({ "task_id": task_id, "wait_until_complete": false })),
        )
        .await
        .expect("non-blocking sub_agent_output must not wait for the executor lock")
        .expect("non-blocking sub_agent_output should return running status");

        let content = result.content.unwrap_or_default();
        assert!(content.contains("Status: Running"));
        assert!(content.contains("non-blocking status check"));

        drop(guard);
        BACKGROUND_TASKS.remove(task_id);
        COMPLETED_BACKGROUND_TASKS.remove(task_id);
        TASK_OUTPUT_THROTTLE.remove(task_id);
    }

    #[tokio::test]
    async fn sub_agent_output_reads_completed_snapshot() {
        let task_id = "subagent_test_completed_snapshot";
        COMPLETED_BACKGROUND_TASKS.remove(task_id);
        remember_completed_task(task_id, Some("session_a".to_string()), "done", true);

        let (_dir, store) = test_store();
        let tool = TaskOutputTool::new("session_a".to_string(), store);
        let result = tool
            .call(json!({ "task_id": task_id }))
            .await
            .expect("sub_agent_output should read completed snapshot");

        let content = result.content.unwrap_or_default();
        assert_eq!(content, "done");

        COMPLETED_BACKGROUND_TASKS.remove(task_id);
    }

    #[tokio::test]
    async fn sub_agent_output_wait_until_complete_marks_result_consumed() {
        let task_id = "subagent_test_consumed_snapshot";
        COMPLETED_BACKGROUND_TASKS.remove(task_id);
        let (_dir, store) = test_store();
        {
            let store_guard = store.as_ref();
            store_guard
                .upsert_execution_context(&ExecutionContext {
                    session_id: "session_a".to_string(),
                    state: RuntimeState::Running,
                    wait_reason: None,
                    queued_user_messages: Vec::new(),
                    current_segment_id: 1,
                    current_step: 0,
                    max_steps: 0,
                    pending_tools: Vec::new(),
                    last_action_summary: None,
                    current_context_tokens: None,
                    max_context_tokens: None,
                    last_event_id: None,
                    version: ExecutionContext::CURRENT_VERSION.to_string(),
                    waiting_on_sub_agent_id: None,
                    awaiting_user_tool_call_id: None,
                    effective_task_objective: None,
                    sub_agent_sessions: vec![task_id.to_string()],
                    pending_sub_agent_completions: vec![SubAgentCompletion {
                        sub_agent_id: task_id.to_string(),
                        parent_session_id: "session_a".to_string(),
                        status: "completed".to_string(),
                        result: Some("done".to_string()),
                        summary: Some("done".to_string()),
                        error: None,
                        tool_calls_count: 1,
                        usage_summary: None,
                        completed_at_ms: chrono::Utc::now().timestamp_millis(),
                        consumed: false,
                        user_error: None,
                    }],
                    pending_final_review: None,
                    pending_completion_reports: Vec::new(),
                    removed_queued_user_message_ids: Vec::new(),
                })
                .expect("failed to upsert execution context");
        }

        remember_completed_task(task_id, Some("session_a".to_string()), "done", true);

        let tool = TaskOutputTool::new("session_a".to_string(), store.clone());
        let result = tool
            .call(json!({ "task_id": task_id, "wait_until_complete": true }))
            .await
            .expect("sub_agent_output should read and consume completed snapshot");

        let content = result.content.unwrap_or_default();
        assert_eq!(content, "done");

        let snapshot_consumed = COMPLETED_BACKGROUND_TASKS
            .get(task_id)
            .map(|entry| entry.consumed)
            .unwrap_or(false);
        assert!(snapshot_consumed);

        let context_consumed = {
            let store_guard = store.as_ref();
            store_guard
                .get_execution_context("session_a")
                .expect("failed to get execution context")
                .and_then(|ctx| {
                    ctx.pending_sub_agent_completions
                        .into_iter()
                        .find(|completion| completion.sub_agent_id == task_id)
                })
                .map(|completion| completion.consumed)
                .unwrap_or(false)
        };
        assert!(context_consumed);

        COMPLETED_BACKGROUND_TASKS.remove(task_id);
    }

    #[test]
    fn completed_snapshot_overwrites_latest_terminal_state() {
        let task_id = "subagent_test_snapshot_overwrite";
        COMPLETED_BACKGROUND_TASKS.remove(task_id);

        remember_completed_task(task_id, Some("session_a".to_string()), "first", true);
        remember_completed_task(task_id, Some("session_a".to_string()), "second", true);

        let snapshot = COMPLETED_BACKGROUND_TASKS
            .get(task_id)
            .map(|entry| entry.output.clone());
        let snapshot = snapshot.expect("snapshot should exist");
        assert_eq!(snapshot, "second");

        COMPLETED_BACKGROUND_TASKS.remove(task_id);
    }

    #[tokio::test]
    async fn sub_agent_output_rejects_non_subagent_prefix() {
        let (_dir, store) = test_store();
        let tool = TaskOutputTool::new("session_a".to_string(), store);
        let error = tool
            .call(json!({ "task_id": "0q508dwjw0400" }))
            .await
            .expect_err("non-subagent session ids should be rejected");

        assert!(error.to_string().contains("task_id must be a sub-agent id"));
    }

    #[tokio::test]
    async fn sub_agent_output_rejects_other_session_snapshot() {
        let task_id = "subagent_test_other_session";
        COMPLETED_BACKGROUND_TASKS.remove(task_id);
        remember_completed_task(
            task_id,
            Some("session_b".to_string()),
            "Status: completed. Latest Output: hidden",
            true,
        );

        let (_dir, store) = test_store();
        let tool = TaskOutputTool::new("session_a".to_string(), store);
        let error = tool
            .call(json!({ "task_id": task_id }))
            .await
            .expect_err("cross-session access should be rejected");

        assert!(error
            .to_string()
            .contains("is not accessible from the current session"));

        COMPLETED_BACKGROUND_TASKS.remove(task_id);
    }

    #[tokio::test]
    async fn sub_agent_output_reads_call_mode_snapshot() {
        let task_id = "subagent_test_call_mode_snapshot";
        COMPLETED_BACKGROUND_TASKS.remove(task_id);
        COMPLETED_BACKGROUND_TASKS.insert(
            task_id.to_string(),
            CompletedTaskSnapshot {
                owner_session_id: Some("session_a".to_string()),
                output: "done".to_string(),
                output_accessible: false,
                consumed: false,
            },
        );

        let (_dir, store) = test_store();
        let tool = TaskOutputTool::new("session_a".to_string(), store);
        let result = tool
            .call(json!({ "task_id": task_id }))
            .await
            .expect("call-mode snapshot should be readable");

        assert_eq!(result.content.as_deref(), Some("done"));

        COMPLETED_BACKGROUND_TASKS.remove(task_id);
    }

    #[tokio::test]
    async fn sub_agent_output_recovers_completed_background_result_from_child_workflow() {
        let task_id = "subagent_test_durable_background";
        COMPLETED_BACKGROUND_TASKS.remove(task_id);
        BACKGROUND_TASKS.remove(task_id);
        let (_dir, store) = test_store();
        {
            let store_guard = store.as_ref();
            let agent = crate::db::Agent::new(
                "agent-test".to_string(),
                "Test Agent".to_string(),
                None,
                Some("primary".to_string()),
                None,
                "Test prompt".to_string(),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(false),
                None,
                Some(false),
                None,
                None,
                Some(false),
                Some(false),
                None,
            );
            store_guard
                .add_agent(&agent)
                .expect("failed to add test agent");
            store_guard
                .create_workflow("session_a", "Parent task", "agent-test", None, None)
                .expect("failed to create parent workflow");
            store_guard
                .create_workflow(task_id, "Child task", "agent-test", None, Some("session_a"))
                .expect("failed to create child workflow");
            let mut context = ExecutionContext::new(task_id.to_string());
            context.state = RuntimeState::Completed;
            store_guard
                .upsert_execution_context(&context)
                .expect("failed to persist completed child context");
            store_guard
                .add_workflow_message(&WorkflowMessage {
                    id: None,
                    session_id: task_id.to_string(),
                    role: "tool".to_string(),
                    message: "Task result submitted".to_string(),
                    reasoning: None,
                    message_kind: "message".to_string(),
                    message_subtype: None,
                    segment_id: 1,
                    source_event_type: None,
                    metadata: Some(json!({
                        "tool_name": crate::tools::TOOL_SUBMIT_RESULT,
                        "structured_content": {
                            "result": "Recovered durable background result",
                            "summary": "Recovered result"
                        }
                    })),
                    attached_context: None,
                    step_type: Some(StepType::Observe.to_string()),
                    step_index: 1,
                    is_error: false,
                    error_type: None,
                    created_at: None,
                })
                .expect("failed to persist submit_result message");
        }

        let tool = TaskOutputTool::new("session_a".to_string(), store.clone());
        let result = tool
            .call(json!({ "task_id": task_id }))
            .await
            .expect("durable background result should be recoverable");
        assert_eq!(
            result.content.as_deref(),
            Some("Recovered durable background result")
        );
        assert_eq!(
            result.structured_content.as_ref().and_then(|value| {
                value
                    .get("recovered_from_child_workflow")
                    .and_then(Value::as_bool)
            }),
            Some(true)
        );

        let other_parent_tool = TaskOutputTool::new("session_b".to_string(), store);
        let error = other_parent_tool
            .call(json!({ "task_id": task_id }))
            .await
            .expect_err("another parent must not read the child result");
        assert!(error.to_string().contains("not found"));
    }

    #[tokio::test]
    async fn sub_agent_output_reads_durable_call_mode_completion() {
        let task_id = "subagent_test_durable_call_mode";
        COMPLETED_BACKGROUND_TASKS.remove(task_id);
        let (_dir, store) = test_store();
        {
            let store_guard = store.as_ref();
            store_guard
                .upsert_execution_context(&ExecutionContext {
                    session_id: "session_a".to_string(),
                    state: RuntimeState::Running,
                    wait_reason: None,
                    queued_user_messages: Vec::new(),
                    current_segment_id: 1,
                    current_step: 0,
                    max_steps: 0,
                    pending_tools: Vec::new(),
                    last_action_summary: None,
                    current_context_tokens: None,
                    max_context_tokens: None,
                    last_event_id: None,
                    version: ExecutionContext::CURRENT_VERSION.to_string(),
                    waiting_on_sub_agent_id: None,
                    awaiting_user_tool_call_id: None,
                    effective_task_objective: None,
                    sub_agent_sessions: Vec::new(),
                    pending_sub_agent_completions: vec![SubAgentCompletion {
                        sub_agent_id: task_id.to_string(),
                        parent_session_id: "session_a".to_string(),
                        status: "completed".to_string(),
                        result: Some("OCR findings".to_string()),
                        summary: Some("OCR summary".to_string()),
                        error: None,
                        tool_calls_count: 2,
                        usage_summary: None,
                        completed_at_ms: chrono::Utc::now().timestamp_millis(),
                        consumed: false,
                        user_error: None,
                    }],
                    pending_final_review: None,
                    pending_completion_reports: Vec::new(),
                    removed_queued_user_message_ids: Vec::new(),
                })
                .expect("failed to upsert execution context");
        }

        let tool = TaskOutputTool::new("session_a".to_string(), store);
        let result = tool
            .call(json!({ "task_id": task_id }))
            .await
            .expect("durable call-mode completion should be readable");

        let message = result.content.unwrap_or_default();
        assert!(message.contains("<tool_result"));
        assert!(message.contains("mode=\"call\""));
        assert!(message.contains("OCR findings"));
    }

    #[tokio::test]
    async fn cleanup_sub_agent_runtime_removes_all_registrations() {
        let task_id = "subagent_test_cleanup_all";
        BACKGROUND_TASKS.remove(task_id);
        WorkflowManager::unregister_session_signal_tx(task_id);
        get_sub_agent_registry().unregister_sub_agent(task_id);

        let manager = Arc::new(WorkflowManager::new());
        let input_sessions = Arc::new(Mutex::new(HashSet::new()));
        let gateway: Arc<dyn Gateway> = Arc::new(RecordingGateway {
            input_sessions: input_sessions.clone(),
        });
        let executor: Arc<Mutex<dyn ReActExecutor>> =
            Arc::new(Mutex::new(DiagnosticMockExecutor::new(task_id.to_string())));
        let (tx, _rx) = mpsc::channel(1);
        manager
            .register_session(
                task_id.to_string(),
                executor.clone(),
                ManagedSessionStatus::Active,
            )
            .expect("child manager registration should succeed");
        WorkflowManager::register_session_signal_tx(task_id.to_string(), tx);
        input_sessions.lock().await.insert(task_id.to_string());
        get_sub_agent_registry()
            .register_sub_agent(task_id.to_string(), "parent-session".to_string());
        BACKGROUND_TASKS.insert(
            task_id.to_string(),
            BackgroundTask::SubAgent {
                owner_session_id: Some("parent-session".to_string()),
                executor,
                lifecycle_factory: None,
                output_accessible: true,
            },
        );

        cleanup_sub_agent_runtime(task_id, &gateway, &manager, "test.cleanup_all").await;

        assert!(!manager.has_session(task_id));
        assert!(
            WorkflowManager::send_signal_to_session(task_id, "approval".to_string())
                .await
                .is_err()
        );
        assert!(!input_sessions.lock().await.contains(task_id));
        assert!(!get_sub_agent_registry().is_sub_agent(task_id));
        assert!(!BACKGROUND_TASKS.contains_key(task_id));
    }

    #[tokio::test]
    async fn stop_background_task_sends_stop_and_preserves_owner() {
        let task_id = "subagent_test_stop_signal";
        COMPLETED_BACKGROUND_TASKS.remove(task_id);
        BACKGROUND_TASKS.remove(task_id);
        WorkflowManager::unregister_session_signal_tx(task_id);

        let (tx, mut rx) = mpsc::channel(1);
        WorkflowManager::register_session_signal_tx(task_id.to_string(), tx);
        BACKGROUND_TASKS.insert(
            task_id.to_string(),
            BackgroundTask::SubAgent {
                owner_session_id: Some("session_a".to_string()),
                executor: Arc::new(Mutex::new(DiagnosticMockExecutor::new(task_id.to_string()))),
                lifecycle_factory: None,
                output_accessible: true,
            },
        );

        assert!(stop_background_task(task_id, None).await);

        let signal = tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv())
            .await
            .expect("stop signal should be delivered before timeout")
            .expect("stop signal channel should yield a message");
        assert_eq!(signal, serde_json::json!({ "type": "stop" }).to_string());

        let snapshot = COMPLETED_BACKGROUND_TASKS
            .get(task_id)
            .expect("completed snapshot should be retained");
        assert_eq!(snapshot.owner_session_id.as_deref(), Some("session_a"));
        assert!(snapshot.output_accessible);
        drop(snapshot);

        COMPLETED_BACKGROUND_TASKS.remove(task_id);
        BACKGROUND_TASKS.remove(task_id);
        WorkflowManager::unregister_session_signal_tx(task_id);
    }

    #[tokio::test]
    async fn sub_agent_run_invokes_code_browse_for_module_scan() {
        let (_dir, store) = test_store();
        let parent_agent = crate::db::Agent::new(
            "diagnostic-parent-agent".to_string(),
            "Diagnostic Parent Agent".to_string(),
            Some("Parent agent fixture for sub-agent diagnostics".to_string()),
            Some("primary".to_string()),
            None,
            "Parent diagnostic system prompt".to_string(),
            None,        // planning_prompt
            None,        // image_recognition_prompt
            None,        // available_tools
            None,        // auto_approve
            None,        // models
            None,        // shell_policy
            None,        // allowed_paths
            Some(false), // final_audit
            None,        // approval_level
            Some(false), // skill_enabled
            None,        // selected_skills
            None,        // phase
            Some(false), // is_system
            Some(false), // disabled
            None,        // max_contexts
        );
        let parent_session_id = "diagnostic_parent_session";
        {
            let store_guard = store.as_ref();
            store_guard
                .add_agent(&parent_agent)
                .expect("failed to create parent agent");
            store_guard
                .create_workflow(
                    parent_session_id,
                    "diagnostic parent workflow",
                    &parent_agent.id,
                    None,
                    None,
                )
                .expect("failed to create parent workflow");
        }

        let captured = Arc::new(Mutex::new(None));
        let factory: Arc<dyn SubAgentFactory> = Arc::new(DiagnosticMockFactory {
            captured: captured.clone(),
        });
        let tsid_generator = Arc::new(TsidGenerator::new(7).expect("failed to create tsid"));
        let tool = TaskTool::new(factory, store, Arc::new(NoopGateway), tsid_generator)
            .with_parent_session(parent_session_id.to_string())
            .with_child_agents(vec![crate::db::Agent::new(
                "0q0xff0pm0400".to_string(),
                "Code Browse".to_string(),
                Some("Read project information before implementation".to_string()),
                Some("child".to_string()),
                Some("diagnostic-parent-agent".to_string()),
                "You read project modules and report concise findings.".to_string(),
                None,        // planning_prompt
                None,        // image_recognition_prompt
                None,        // available_tools
                None,        // auto_approve
                None,        // models
                None,        // shell_policy
                None,        // allowed_paths
                Some(false), // final_audit
                None,        // approval_level
                Some(false), // skill_enabled
                None,        // selected_skills
                None,        // phase
                Some(false), // is_system
                Some(false), // disabled
                None,        // max_contexts
            )]);

        let prompt = "Scan module `src-tauri/src/workflow/react/orchestrator.rs`. \
            Report the key responsibilities, sub_agent_run/sub_agent_output flow, \
            and any obvious risk areas. Do not modify files.";
        let result = tool
            .call(json!({
                "description": "Scan orchestrator module",
                "prompt": prompt,
                "child_agent_name": "Code Browse",
                "execution_mode": "call"
            }))
            .await
            .expect("sub_agent_run should invoke Code Browse");

        let content = result.content.unwrap_or_default();
        assert!(content.contains("\"status\":\"waiting\""));
        assert!(content.contains("\"task_id\":\"subagent_"));
        let task_id = result
            .structured_content
            .as_ref()
            .and_then(|value| value.get("task_id"))
            .and_then(|value| value.as_str())
            .expect("sub_agent_run result should include task_id")
            .to_string();
        assert_eq!(
            result
                .structured_content
                .as_ref()
                .and_then(|value| value.get("agent_name"))
                .and_then(|value| value.as_str()),
            Some("Code Browse")
        );
        assert_eq!(
            result
                .structured_content
                .as_ref()
                .and_then(|value| value.get("task"))
                .and_then(|value| value.as_str()),
            Some(prompt)
        );

        let captured = captured.lock().await;
        let captured = captured.as_ref().expect("factory should be called");
        assert_eq!(captured.agent_id, "0q0xff0pm0400");
        assert!(captured.session_id.starts_with("subagent_"));
        assert_eq!(captured.subagent_type, "Code Browse");
        assert_eq!(
            captured.parent_session_id.as_deref(),
            Some(parent_session_id)
        );
        assert_eq!(captured.task, prompt);

        for _ in 0..20 {
            if COMPLETED_BACKGROUND_TASKS.contains_key(&task_id) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        COMPLETED_BACKGROUND_TASKS.remove(&task_id);
    }

    #[tokio::test]
    async fn default_factory_persists_child_user_message_and_parent_workspace() {
        let (dir, store) = test_store();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("failed to create workspace");
        let workspace = workspace
            .canonicalize()
            .expect("failed to canonicalize workspace");

        let parent_agent = crate::db::Agent::new(
            "parent-agent".to_string(),
            "Parent Agent".to_string(),
            None,
            Some("primary".to_string()),
            None,
            "Parent prompt".to_string(),
            None,        // planning_prompt
            None,        // image_recognition_prompt
            None,        // available_tools
            None,        // auto_approve
            None,        // models
            None,        // shell_policy
            None,        // allowed_paths
            Some(false), // final_audit
            None,        // approval_level
            Some(false), // skill_enabled
            None,        // selected_skills
            None,        // phase
            Some(true),  // is_system
            Some(false), // disabled
            None,        // max_contexts
        );
        let child_agent = crate::db::Agent::new(
            "child-agent".to_string(),
            "Code Browse".to_string(),
            None,
            Some("child".to_string()),
            Some(parent_agent.id.clone()),
            "Child prompt".to_string(),
            None, // planning_prompt
            None, // image_recognition_prompt
            Some(
                serde_json::to_string(&vec![
                    crate::tools::TOOL_READ_FILE,
                    crate::tools::TOOL_BASH,
                    crate::tools::TOOL_SUB_AGENT_RUN,
                ])
                .expect("tools json"),
            ), // available_tools
            Some(
                serde_json::to_string(&vec![crate::tools::TOOL_READ_FILE, crate::tools::TOOL_BASH])
                    .expect("auto approve json"),
            ), // auto_approve
            None, // models
            Some(
                serde_json::json!([
                    { "pattern": "^git status$", "decision": "deny" },
                    { "pattern": "^cargo build$", "decision": "review" }
                ])
                .to_string(),
            ), // shell_policy
            None, // allowed_paths
            Some(false), // final_audit
            None, // approval_level
            Some(false), // skill_enabled
            None, // selected_skills
            None, // phase
            Some(false), // is_system
            Some(false), // disabled
            None, // max_contexts
        );
        let parent_session_id = "parent-session";
        let child_session_id = "subagent_child_test";
        let task = "Inspect the workflow module and report the key risks.";
        let parent_config = AgentConfig {
            allowed_paths: Some(vec![workspace.to_string_lossy().to_string()]),
            shell_policy: Some(vec![
                // Same pattern as the child rule: the child's Deny stays authoritative.
                crate::tools::ShellPolicyRule {
                    pattern: "^git status$".to_string(),
                    decision: crate::tools::ShellDecision::Allow,
                    description: None,
                },
                // Inherited non-Allow rules are never appended.
                crate::tools::ShellPolicyRule {
                    pattern: "^rm -rf".to_string(),
                    decision: crate::tools::ShellDecision::Review("dangerous".to_string()),
                    description: None,
                },
                // Non-conflicting Allow rule stays cumulative.
                crate::tools::ShellPolicyRule {
                    pattern: "^cargo test$".to_string(),
                    decision: crate::tools::ShellDecision::Allow,
                    description: None,
                },
            ]),
            ..AgentConfig::default()
        };

        {
            let store_guard = store.as_ref();
            store_guard
                .add_agent(&parent_agent)
                .expect("failed to add parent agent");
            store_guard
                .add_agent(&child_agent)
                .expect("failed to add child agent");
            store_guard
                .create_workflow(
                    parent_session_id,
                    "Parent workflow",
                    &parent_agent.id,
                    Some(parent_config.to_json()),
                    None,
                )
                .expect("failed to create parent workflow");
        }

        let chat_state = ChatState::new(Arc::new(WindowChannels::new()), None, store.clone());
        let factory = DefaultSubAgentFactory {
            main_store: store.clone(),
            chat_state,
            gateway: Arc::new(NoopGateway),
            workflow_manager: Arc::new(WorkflowManager::new()),
            app_data_dir: dir.path().to_path_buf(),
            tsid_generator: Arc::new(TsidGenerator::new(7).expect("failed to create tsid")),
        };

        let _executor = factory
            .create_executor(
                &child_agent.id,
                child_session_id,
                task,
                &child_agent.name,
                Some(parent_session_id),
            )
            .await
            .expect("failed to create child executor");

        let snapshot = {
            let store_guard = store.as_ref();
            store_guard
                .get_workflow_snapshot(child_session_id)
                .expect("failed to read child snapshot")
        };
        assert_eq!(snapshot.messages.len(), 1);
        assert_eq!(snapshot.messages[0].role, "user");
        assert_eq!(snapshot.messages[0].message, task);

        let config = snapshot
            .workflow
            .agent_config
            .as_deref()
            .and_then(AgentConfig::from_json)
            .expect("child workflow config should parse");
        assert_eq!(
            config.allowed_paths,
            Some(vec![workspace.to_string_lossy().to_string()])
        );
        // Nested delegation is filtered out; the shell tool stays, because the child owns it.
        assert_eq!(
            config.available_tools,
            Some(vec![
                crate::tools::TOOL_READ_FILE.to_string(),
                crate::tools::TOOL_BASH.to_string()
            ])
        );
        assert_eq!(
            config.auto_approve,
            Some(vec![crate::tools::TOOL_READ_FILE.to_string()])
        );

        // The child's own shell rules stay authoritative; the parent contributes only its
        // non-conflicting Allow rules, so the workflow shell policy stays cumulative.
        let shell_rules = config
            .shell_policy
            .as_ref()
            .expect("child shell policy should be inherited");
        assert_eq!(shell_rules.len(), 3);
        assert_eq!(shell_rules[0].pattern, "^git status$");
        assert!(matches!(
            shell_rules[0].decision,
            crate::tools::ShellDecision::Deny(_)
        ));
        assert_eq!(shell_rules[1].pattern, "^cargo build$");
        assert!(matches!(
            shell_rules[1].decision,
            crate::tools::ShellDecision::Review(_)
        ));
        assert_eq!(shell_rules[2].pattern, "^cargo test$");
        assert!(matches!(
            shell_rules[2].decision,
            crate::tools::ShellDecision::Allow
        ));

        // A read-only child inherits the same workspace, because authorized roots gate
        // reads as well as writes.
        let read_only_child = crate::db::Agent::new(
            "child-read-only".to_string(),
            "Code Review".to_string(),
            None,
            Some("child".to_string()),
            Some(parent_agent.id.clone()),
            "Child prompt".to_string(),
            None, // planning_prompt
            None, // image_recognition_prompt
            Some(serde_json::to_string(&vec![crate::tools::TOOL_READ_FILE]).expect("tools json")), // available_tools
            Some(
                serde_json::to_string(&vec![crate::tools::TOOL_READ_FILE])
                    .expect("auto approve json"),
            ), // auto_approve
            None,        // models
            None,        // shell_policy
            None,        // allowed_paths
            Some(false), // final_audit
            None,        // approval_level
            Some(false), // skill_enabled
            None,        // selected_skills
            None,        // phase
            Some(false), // is_system
            Some(false), // disabled
            None,        // max_contexts
        );

        {
            let store_guard = store.as_ref();
            store_guard
                .add_agent(&read_only_child)
                .expect("failed to add read-only child agent");
        }

        factory
            .create_executor(
                &read_only_child.id,
                "subagent_child_read_only_test",
                task,
                &read_only_child.name,
                Some(parent_session_id),
            )
            .await
            .expect("failed to create read-only child executor");

        let read_only_config = {
            let store_guard = store.as_ref();
            store_guard
                .get_workflow_snapshot("subagent_child_read_only_test")
                .expect("failed to read read-only child snapshot")
                .workflow
                .agent_config
                .as_deref()
                .and_then(AgentConfig::from_json)
                .expect("read-only child workflow config should parse")
        };
        assert_eq!(
            read_only_config.allowed_paths,
            Some(vec![workspace.to_string_lossy().to_string()])
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "diagnostic test: uses local dev_data/chatspeed.db and a live model/proxy"]
    async fn diagnostic_run_real_code_browse_sub_agent_for_module_scan() {
        let db_path = std::env::var("CHATSPEED_DIAGNOSTIC_DB")
            .map(PathBuf::from)
            .unwrap_or_else(|_| repo_root().join("dev_data").join("chatspeed.db"));
        let app_data_dir = std::env::var("CHATSPEED_DIAGNOSTIC_APP_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                db_path
                    .parent()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| repo_root().join("dev_data"))
            });
        let timeout_secs = std::env::var("CHATSPEED_DIAGNOSTIC_TIMEOUT_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(120);

        eprintln!("diagnostic db: {}", db_path.display());
        eprintln!("diagnostic app_data_dir: {}", app_data_dir.display());
        eprintln!("diagnostic timeout: {}s", timeout_secs);

        let main_store =
            Arc::new(MainStore::new(&db_path).expect("failed to open diagnostic MainStore"));
        let code_browse_agent = {
            let store = main_store.as_ref();
            store
                .get_agent("0q0xff0pm0400")
                .expect("failed to query Code Browse agent")
                .expect("Code Browse agent 0q0xff0pm0400 not found")
        };
        assert_eq!(code_browse_agent.name, "Code Browse");

        let tsid_generator = Arc::new(TsidGenerator::new(8).expect("failed to create tsid"));
        let parent_agent_id = format!(
            "diagnostic-parent-agent-{}",
            tsid_generator
                .generate()
                .expect("failed to generate parent agent id")
        );
        let parent_session_id = format!(
            "diagnostic_parent_{}",
            tsid_generator
                .generate()
                .expect("failed to generate parent id")
        );
        let parent_agent = crate::db::Agent::new(
            parent_agent_id.clone(),
            format!("Diagnostic Parent Agent {}", parent_agent_id),
            Some("Temporary parent agent for Code Browse diagnostic test".to_string()),
            Some("primary".to_string()),
            None,
            "Parent diagnostic system prompt".to_string(),
            None,        // planning_prompt
            None,        // image_recognition_prompt
            None,        // available_tools
            None,        // auto_approve
            None,        // models
            None,        // shell_policy
            None,        // allowed_paths
            Some(false), // final_audit
            None,        // approval_level
            Some(false), // skill_enabled
            None,        // selected_skills
            None,        // phase
            Some(false), // is_system
            Some(false), // disabled
            None,        // max_contexts
        );
        let parent_config = AgentConfig {
            allowed_paths: Some(vec![repo_root().to_string_lossy().to_string()]),
            ..AgentConfig::default()
        };
        {
            let store = main_store.as_ref();
            store
                .add_agent(&parent_agent)
                .expect("failed to create diagnostic parent agent");
            store
                .create_workflow(
                    &parent_session_id,
                    "Diagnostic parent workflow for Code Browse sub-agent",
                    &parent_agent_id,
                    Some(parent_config.to_json()),
                    None,
                )
                .expect("failed to create diagnostic parent workflow");
        }

        let chat_state = ChatState::new(Arc::new(WindowChannels::new()), None, main_store.clone());
        let gateway: Arc<dyn Gateway> = Arc::new(NoopGateway);
        let factory: Arc<dyn SubAgentFactory> = Arc::new(DefaultSubAgentFactory {
            main_store: main_store.clone(),
            chat_state,
            gateway,
            workflow_manager: Arc::new(WorkflowManager::new()),
            app_data_dir,
            tsid_generator: tsid_generator.clone(),
        });

        let tool = TaskTool::new(factory, main_store, Arc::new(NoopGateway), tsid_generator)
            .with_parent_session(parent_session_id.clone())
            .with_child_agents(vec![code_browse_agent]);

        let prompt = "Scan module `src-tauri/src/workflow/react/orchestrator.rs`. \
            Report the key responsibilities, the sub_agent_run/sub_agent_output execution flow, \
            and any likely cause of failures when Code Browse is launched as a pre-task. \
            Do not modify files. Keep the result concise.";
        let result = tool
            .call(json!({
                "description": "Scan orchestrator module",
                "prompt": prompt,
                "child_agent_name": "Code Browse",
                "execution_mode": "call"
            }))
            .await
            .unwrap_or_else(|error| panic!("sub_agent_run failed before execution: {}", error));

        eprintln!("sub_agent_run result: {:?}", result);
        let task_id = result
            .structured_content
            .as_ref()
            .and_then(|value| value.get("task_id"))
            .and_then(|value| value.as_str())
            .expect("sub_agent_run result should include task_id")
            .to_string();
        eprintln!("diagnostic sub-agent task_id: {}", task_id);

        let started_at = std::time::Instant::now();
        loop {
            if let Some(snapshot) = COMPLETED_BACKGROUND_TASKS.get(&task_id) {
                eprintln!("diagnostic completed output:\n{}", snapshot.output);
                assert!(
                    !snapshot.output.contains("Status: failed"),
                    "Code Browse sub-agent failed: {}",
                    snapshot.output
                );
                break;
            }

            if started_at.elapsed() > std::time::Duration::from_secs(timeout_secs) {
                let active = super::list_background_task_ids_for_owner(&parent_session_id);
                panic!(
                    "Code Browse sub-agent did not complete within {}s. task_id={}, active_tasks={:?}",
                    timeout_secs, task_id, active
                );
            }

            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }
}
