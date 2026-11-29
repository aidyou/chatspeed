use crate::db::{MainStore, WorkflowAiContextMessage, WorkflowMessage};
use crate::libs::tsid::TsidGenerator;
use crate::tools::TOOL_COMPLETE_WORKFLOW;
use crate::workflow::react::error::WorkflowEngineError;
use crate::workflow::react::runtime_observation::{
    is_runtime_observation, runtime_observation_metadata, runtime_observation_type,
    RuntimeObservationLlmVisibility, RuntimeObservationType, MESSAGE_KIND_RUNTIME_OBSERVATION,
};
use crate::workflow::react::types::{
    EffectiveTaskObjective, StepType, TaskGoalLedger, TaskGoalSourcePreview, TaskGoalState,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Semaphore;

const CONTEXT_PRESSURE_COMPRESSION_THRESHOLD: f64 = 0.90;
// Keep checkpoint retention independent from the headroom needed to trigger compression.
const CONTEXT_PRESSURE_RETAINED_TOKEN_RATIO: f64 = 0.25;
const UNREFERENCED_CONTEXT_CONTENT_CHAR_LIMIT: usize = 20_000;
const TASK_GOAL_LEDGER_PREVIEW_LIMIT: usize = 6;
const TASK_GOAL_LEDGER_PREVIEW_CHAR_LIMIT: usize = 1_200;

/// ContextManager manages durable transcript history plus the AI-only context projection cache.
pub struct ContextManager {
    pub session_id: String,
    pub main_store: Arc<MainStore>,
    pub max_tokens: usize,
    /// Max output tokens the main LLM request reserves against `max_tokens`. Providers
    /// count requested output against the same window, so the pressure check must budget
    /// for it before the conversation estimate.
    pub output_reserve_tokens: usize,
    /// Estimated tokens of the consolidated system prompt plus tool schemas from the most
    /// recent main request. The conversation projection omits both, so without this the
    /// pressure check and the status panel understate what the provider actually receives.
    pub request_overhead_tokens: f64,
    pub messages: Vec<WorkflowMessage>,
    pub ai_context_messages: Vec<WorkflowAiContextMessage>,
    pub current_segment_id: i32,
    pub tsid_generator: Arc<TsidGenerator>,
    /// Semaphore to control concurrent operations if needed
    pub semaphore: Arc<Semaphore>,
}

impl ContextManager {
    pub(crate) fn sanitize_reasoning_content(reasoning: Option<String>) -> Option<String> {
        let reasoning = reasoning?;
        let trimmed = reasoning.trim();
        if trimmed.is_empty() {
            return None;
        }

        let sanitized = trimmed
            .trim_start_matches("<think>")
            .trim_start_matches("<THINK>")
            .trim_start_matches("<thought>")
            .trim_start_matches("<THOUGHT>")
            .trim_end_matches("</think>")
            .trim_end_matches("</THINK>")
            .trim_end_matches("</thought>")
            .trim_end_matches("</THOUGHT>")
            .trim()
            .to_string();

        if sanitized.is_empty() {
            None
        } else {
            Some(sanitized)
        }
    }

    fn is_summary_message(message: &WorkflowMessage) -> bool {
        message.message_kind == "summary"
    }

    pub(crate) fn is_compression_summary_message(message: &WorkflowMessage) -> bool {
        let Some(meta) = message.metadata.as_ref() else {
            return false;
        };

        message.message_kind == "summary"
            && message.message_subtype.as_deref() == Some("compression")
            && meta.get("compressed_until_message_id").is_some()
    }

    pub(crate) fn is_manual_clear_context_message(message: &WorkflowMessage) -> bool {
        message.message_kind == "summary"
            && message.message_subtype.as_deref() == Some("manual_clear_context")
    }

    fn metadata_marks_successful_completion(
        metadata: Option<&serde_json::Value>,
        is_error: bool,
    ) -> bool {
        if is_error {
            return false;
        }

        let Some(meta) = metadata else {
            return false;
        };

        let is_completion_tool = meta
            .get("tool_name")
            .and_then(|v| v.as_str())
            .map(|tool_name| tool_name == TOOL_COMPLETE_WORKFLOW)
            .unwrap_or(false);
        if !is_completion_tool {
            return false;
        }

        let execution_status = meta
            .get("execution_status")
            .and_then(|v| v.as_str())
            .unwrap_or("completed");
        let approval_status = meta
            .get("approval_status")
            .and_then(|v| v.as_str())
            .unwrap_or("approved");

        execution_status == "completed"
            && approval_status != "pending"
            && approval_status != "rejected"
    }

    pub(crate) fn is_successful_completion_message(message: &WorkflowMessage) -> bool {
        if message.role != "tool" {
            return false;
        }

        Self::metadata_marks_successful_completion(message.metadata.as_ref(), message.is_error)
    }

    fn latest_summary_message(messages: &[WorkflowMessage]) -> Option<&WorkflowMessage> {
        messages.iter().rev().find(|m| {
            Self::is_compression_summary_message(m) || Self::is_manual_clear_context_message(m)
        })
    }

    fn latest_summary_boundary_id(messages: &[WorkflowMessage]) -> Option<i64> {
        Self::latest_summary_message(messages).and_then(|message| {
            message
                .metadata
                .as_ref()
                .and_then(|meta| meta.get("compressed_until_message_id"))
                .and_then(|v| v.as_i64())
        })
    }

    fn latest_successful_completion_index(messages: &[WorkflowMessage]) -> Option<usize> {
        messages
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, message)| {
                if Self::is_successful_completion_message(message) {
                    Some(index)
                } else {
                    None
                }
            })
    }

    fn latest_summary_index(messages: &[WorkflowMessage]) -> Option<usize> {
        messages.iter().rposition(|message| {
            Self::is_compression_summary_message(message)
                || Self::is_manual_clear_context_message(message)
        })
    }

    fn latest_manual_clear_context_index(messages: &[WorkflowMessage]) -> Option<usize> {
        messages
            .iter()
            .rposition(Self::is_manual_clear_context_message)
    }

    fn estimate_context_message_tokens(message: &WorkflowAiContextMessage) -> f64 {
        let mut total = crate::ccproxy::utils::token_estimator::estimate_tokens(&message.message);

        if let Some(reasoning) = message.reasoning.as_deref() {
            total += crate::ccproxy::utils::token_estimator::estimate_tokens(reasoning);
        }

        total
    }

    fn rebuild_compacted_messages(
        messages: &[WorkflowMessage],
        max_tokens: usize,
    ) -> Vec<WorkflowMessage> {
        let latest_summary = match Self::latest_summary_message(messages).cloned() {
            Some(summary) => summary,
            None => {
                let _ = max_tokens;
                return messages.to_vec();
            }
        };

        let Some(compressed_until_message_id) = Self::latest_summary_boundary_id(messages) else {
            return messages.to_vec();
        };
        let latest_summary_id = latest_summary.id;
        let latest_manual_clear = Self::latest_manual_clear_context_index(messages)
            .and_then(|index| messages.get(index))
            .cloned();
        let latest_manual_clear_id = latest_manual_clear.as_ref().and_then(|message| message.id);
        let active_task_anchor_ids = Self::active_task_anchor_message_ids(messages);
        let permanent_user_anchor_ids = Self::permanent_user_anchor_message_ids(messages);
        let mut compacted = Vec::new();

        if latest_manual_clear_id != latest_summary_id {
            if let Some(manual_clear) = latest_manual_clear {
                compacted.push(manual_clear);
            }
        }

        compacted.extend(
            messages
                .iter()
                .filter(|message| {
                    message.id.is_some_and(|id| {
                        permanent_user_anchor_ids.contains(&id)
                            || (id <= compressed_until_message_id
                                && active_task_anchor_ids.contains(&id))
                    })
                })
                .cloned(),
        );
        compacted.push(latest_summary);
        compacted.extend(
            messages
                .iter()
                .filter(|message| {
                    !Self::is_summary_message(message)
                        && message
                            .id
                            .is_some_and(|id| id > compressed_until_message_id)
                })
                .cloned(),
        );
        compacted
    }

    /// Removes runtime `<SYSTEM_REMINDER>` blocks before a "is this the user's
    /// own wording" decision, so runtime notices never read as user prose.
    ///
    /// Only the closing tag is a guaranteed boundary. An opening tag without a
    /// closing tag therefore marks the remainder as runtime text and is dropped
    /// to the end; passing it through unchanged would leak the (usually English)
    /// runtime notice into the user's prose.
    pub(crate) fn strip_system_reminder_blocks(content: &str) -> String {
        const START: &str = "<SYSTEM_REMINDER>";
        const END: &str = "</SYSTEM_REMINDER>";

        let mut stripped = String::with_capacity(content.len());
        let mut remainder = content;
        while let Some(start) = remainder.find(START) {
            let after_start = &remainder[start + START.len()..];
            let Some(end) = after_start.find(END) else {
                stripped.push_str(&remainder[..start]);
                return stripped;
            };
            stripped.push_str(&remainder[..start]);
            remainder = &after_start[end + END.len()..];
        }
        stripped.push_str(remainder);
        stripped
    }

    /// Content view for one-shot language detection: the user's own prose with
    /// runtime reminders and the reference blocks we inject ourselves removed.
    ///
    /// The language judged is the user's question or description, so referenced
    /// file content, directory listings, image details, and quoted assistant
    /// text must never reach the detector as if they were the user's words.
    pub(crate) fn user_prose_for_language_detection(content: &str) -> String {
        const INJECTED_BLOCK_TAGS: [&str; 4] =
            ["file_content", "list_dir", "img_detail", "quoted-response"];
        let mut prose = Self::strip_system_reminder_blocks(content);
        for tag in INJECTED_BLOCK_TAGS {
            prose = Self::strip_tagged_block(&prose, tag);
        }
        prose
    }

    /// Removes every `<tag ...>...</tag>` block, including an unterminated block
    /// whose opening tag is never closed.
    fn strip_tagged_block(content: &str, tag: &str) -> String {
        let open = format!("<{tag}");
        let close = format!("</{tag}>");
        let mut stripped = String::with_capacity(content.len());
        let mut remainder = content;
        while let Some(start) = remainder.find(&open) {
            let after_open = &remainder[start..];
            let Some(end) = after_open.find(&close) else {
                stripped.push_str(&remainder[..start]);
                return stripped;
            };
            stripped.push_str(&remainder[..start]);
            remainder = &after_open[end + close.len()..];
        }
        stripped.push_str(remainder);
        stripped
    }

    /// Reads the durable detected-language marker stored on a
    /// fresh-conversation user message by the one-shot lite-model detection.
    pub(crate) fn detected_language_from_metadata(metadata: Option<&Value>) -> Option<String> {
        metadata?
            .get("detected_language")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    }

    /// Builds the static language directive appended after the user input in
    /// the AI projection. Rendered deterministically from durable metadata;
    /// never re-generated per LLM call.
    fn language_directive_reminder(language: &str) -> String {
        crate::workflow::react::prompts::LANGUAGE_DIRECTIVE_REMINDER_TEMPLATE
            .replace("{language}", language)
    }

    pub(crate) fn is_user_authored_task_message(message: &WorkflowMessage) -> bool {
        let metadata = message.metadata.as_ref();
        message.role == "user"
            && message.step_type.as_deref() != Some("observe")
            && message
                .source_event_type
                .as_deref()
                .is_none_or(|source| source == "user_input_received")
            && message.message_kind != "runtime_observation"
            && message.message_subtype.as_deref() != Some("approved_plan")
            && message.message_subtype.as_deref() != Some("final_review_feedback")
            && !crate::workflow::react::runtime_observation::is_runtime_observation(metadata)
            && !metadata.is_some_and(|metadata| {
                metadata.get("review_display_state").is_some()
                    || metadata.get("review_verdict").is_some()
                    || metadata.get("runtime_observation").is_some()
            })
            && (!Self::strip_system_reminder_blocks(&message.message)
                .trim()
                .is_empty()
                || message
                    .attached_context
                    .as_deref()
                    .is_some_and(|attached| !attached.trim().is_empty()))
    }

    /// Returns true only for user messages that define task scope rather than answering an
    /// `ask_user` prompt or carrying a runtime control payload.
    pub(crate) fn is_effective_task_objective_directive(message: &WorkflowMessage) -> bool {
        Self::is_user_authored_task_message(message)
            && !message.metadata.as_ref().is_some_and(|metadata| {
                metadata
                    .get("ask_user_response")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                    || metadata
                        .get("tool_call_id")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|tool_call_id| !tool_call_id.trim().is_empty())
            })
    }

    pub(crate) fn effective_task_objective_from_durable_messages(
        messages: &[WorkflowMessage],
    ) -> Option<EffectiveTaskObjective> {
        let manual_clear_start = Self::latest_manual_clear_context_index(messages)
            .map(|index| index + 1)
            .unwrap_or(0);

        messages
            .iter()
            .skip(manual_clear_start)
            .filter(|message| Self::is_effective_task_objective_directive(message))
            .filter_map(|message| {
                message
                    .id
                    .map(|source_message_id| (source_message_id, message.message.clone()))
            })
            .fold(None, |objective, (source_message_id, content)| {
                Some(match objective {
                    Some(mut objective) => {
                        objective.append_directive(source_message_id, content);
                        objective
                    }
                    None => EffectiveTaskObjective::new(source_message_id, content),
                })
            })
    }

    pub(crate) fn effective_task_objective_from_durable_history(
        &self,
    ) -> Result<Option<EffectiveTaskObjective>, WorkflowEngineError> {
        let messages = self.main_store.get_workflow_context_history(&self.session_id)?;
        Ok(Self::effective_task_objective_from_durable_messages(&messages))
    }

    fn latest_task_goal_state_before_boundary(
        messages: &[WorkflowMessage],
        compressed_until_message_id: i64,
    ) -> Option<TaskGoalState> {
        let start_index = Self::latest_manual_clear_context_index(messages)
            .map(|index| index + 1)
            .unwrap_or(0);
        messages[start_index..].iter().rev().find_map(|message| {
            if message.message_subtype.as_deref() != Some("current_task_goal") {
                return None;
            }
            let data = message.metadata.as_ref()?.get("data")?;
            let state_boundary = data
                .get("compressed_until_message_id")
                .and_then(serde_json::Value::as_i64)?;
            if state_boundary > compressed_until_message_id {
                return None;
            }
            serde_json::from_value(data.get("task_goal_state")?.clone()).ok()
        })
    }

    fn bounded_task_goal_preview(content: &str) -> String {
        let content = content.trim();
        if content.chars().count() <= TASK_GOAL_LEDGER_PREVIEW_CHAR_LIMIT {
            return content.to_string();
        }

        let retained = TASK_GOAL_LEDGER_PREVIEW_CHAR_LIMIT.saturating_sub(80);
        let head = content.chars().take(retained).collect::<String>();
        format!(
            "{head}\n<GOAL_SOURCE_PREVIEW_TRUNCATED omitted_chars=\"{}\" />",
            content.chars().count().saturating_sub(retained)
        )
    }

    fn task_goal_source_previews(directives: &[&WorkflowMessage]) -> Vec<TaskGoalSourcePreview> {
        if directives.is_empty() {
            return Vec::new();
        }

        let mut selected = Vec::new();
        if directives.len() > TASK_GOAL_LEDGER_PREVIEW_LIMIT {
            selected.push(directives[0]);
        }
        let trailing = TASK_GOAL_LEDGER_PREVIEW_LIMIT.saturating_sub(selected.len());
        let start = directives.len().saturating_sub(trailing);
        selected.extend_from_slice(&directives[start..]);

        selected
            .into_iter()
            .filter_map(|message| {
                let source_message_id = message.id?;
                let content = Self::strip_system_reminder_blocks(
                    &Self::content_for_context_projection(message),
                );
                Some(TaskGoalSourcePreview {
                    source_message_id,
                    content: Self::bounded_task_goal_preview(&content),
                })
            })
            .collect()
    }

    fn task_goal_ledger_from_durable_messages(
        messages: &[WorkflowMessage],
        compressed_until_message_id: i64,
    ) -> TaskGoalLedger {
        let manual_clear_start = Self::latest_manual_clear_context_index(messages)
            .map(|index| index + 1)
            .unwrap_or(0);
        let directives = messages[manual_clear_start..]
            .iter()
            .filter(|message| {
                message
                    .id
                    .is_some_and(|message_id| message_id <= compressed_until_message_id)
            })
            .filter(|message| Self::is_effective_task_objective_directive(message))
            .collect::<Vec<_>>();
        let source_message_ids = directives
            .iter()
            .filter_map(|message| message.id)
            .collect::<Vec<_>>();
        let latest_directive_id = source_message_ids.last().copied();
        let latest_completion_id = messages[manual_clear_start..]
            .iter()
            .filter(|message| {
                message
                    .id
                    .is_some_and(|message_id| message_id <= compressed_until_message_id)
                    && Self::is_successful_completion_message(message)
            })
            .filter_map(|message| message.id)
            .last();
        let completion_evidence_message_id = latest_completion_id.filter(|completion_id| {
            latest_directive_id
                .map(|directive_id| *completion_id > directive_id)
                .unwrap_or(false)
        });

        TaskGoalLedger {
            source_previews: Self::task_goal_source_previews(&directives),
            source_message_ids,
            previous_state: Self::latest_task_goal_state_before_boundary(
                messages,
                compressed_until_message_id,
            ),
            requires_active_goal: latest_directive_id.is_some()
                && completion_evidence_message_id.is_none(),
            completion_evidence_message_id,
            // Assigned by the goal tracker at the blocking compression boundary.
            tracked_current_goal: None,
        }
    }

    pub(crate) fn task_goal_ledger_for_compression(
        &self,
        compressed_until_message_id: i64,
    ) -> Result<TaskGoalLedger, WorkflowEngineError> {
        let messages = self.main_store.get_workflow_context_history(&self.session_id)?;
        Ok(Self::task_goal_ledger_from_durable_messages(
            &messages,
            compressed_until_message_id,
        ))
    }

    fn current_task_goal_observation(
        &self,
        task_goal_state: TaskGoalState,
        compressed_until_message_id: i64,
        step_index: i32,
    ) -> Result<WorkflowMessage, WorkflowEngineError> {
        let model_state = json!({
            "version": task_goal_state.version,
            "status": task_goal_state.status,
            "current_goal": task_goal_state.current_goal,
            "source_count": task_goal_state.source_message_ids.len(),
            "latest_source_message_id": task_goal_state.source_message_ids.last(),
            "latest_directive": task_goal_state.latest_directive,
            "completion_evidence_message_id": task_goal_state.completion_evidence_message_id,
        });
        let state_json = serde_json::to_string(&model_state).map_err(|error| {
            WorkflowEngineError::General(format!(
                "serialize compact task goal state for compression: {error}"
            ))
        })?;
        let llm_content = format!(
            "<CURRENT_TASK_GOAL>\n{}\n</CURRENT_TASK_GOAL>\n\n<SYSTEM_REMINDER>\nThis is the fixed current-task goal state written at the compression boundary. Its source authority and completion evidence were validated by the runtime from durable user messages. The bounded latest_directive is the highest-precedence user intent captured at this boundary: use it to preserve the requested execution mode over older instructions. Continue an active goal; do not treat this record, a compression summary, or a todo snapshot as permission to drop or redefine the user task. Later raw-tail user messages are newer and may refine the goal.\n</SYSTEM_REMINDER>",
            state_json
        );
        let message_id = self
            .tsid_generator
            .generate_u64()
            .map_err(WorkflowEngineError::General)?;

        Ok(WorkflowMessage {
            id: Some(message_id as i64),
            session_id: self.session_id.clone(),
            role: "user".to_string(),
            message: llm_content.clone(),
            reasoning: None,
            message_kind: MESSAGE_KIND_RUNTIME_OBSERVATION.to_string(),
            message_subtype: Some("current_task_goal".to_string()),
            segment_id: self.current_segment_id,
            source_event_type: Some("current_task_goal_snapshot".to_string()),
            metadata: Some(runtime_observation_metadata(
                RuntimeObservationType::CurrentTaskGoal,
                json!({
                    "compressed_until_message_id": compressed_until_message_id,
                    "task_goal_state": task_goal_state,
                    "llm_content": llm_content,
                }),
            )),
            attached_context: None,
            step_type: Some("observe".to_string()),
            step_index,
            is_error: false,
            error_type: None,
            created_at: None,
        })
    }

    fn current_approved_plan_index(messages: &[WorkflowMessage]) -> Option<usize> {
        let completion_start = Self::latest_successful_completion_index(messages)
            .map_or(0, |index| index + 1);
        let clear_start = Self::latest_manual_clear_context_index(messages)
            .map_or(0, |index| index + 1);
        let task_start = completion_start.max(clear_start);
        messages[task_start..]
            .iter()
            .rposition(|message| message.message_subtype.as_deref() == Some("approved_plan"))
            .map(|index| task_start + index)
    }

    fn permanent_user_anchor_message_ids(messages: &[WorkflowMessage]) -> HashSet<i64> {
        if Self::current_approved_plan_index(messages).is_some() {
            return HashSet::new();
        }
        let manual_clear_start = Self::latest_manual_clear_context_index(messages)
            .map(|index| index + 1)
            .unwrap_or(0);
        messages[manual_clear_start..]
            .iter()
            .find(|message| Self::is_user_authored_task_message(message))
            .and_then(|message| message.id)
            .into_iter()
            .collect()
    }

    fn active_task_anchor_message_ids(messages: &[WorkflowMessage]) -> HashSet<i64> {
        let task_start = Self::current_approved_plan_index(messages).unwrap_or_else(|| {
            let completion_start = Self::latest_successful_completion_index(messages)
                .map(|index| index + 1)
                .unwrap_or(0);
            let manual_clear_start = Self::latest_manual_clear_context_index(messages)
                .map(|index| index + 1)
                .unwrap_or(0);
            completion_start.max(manual_clear_start)
        });

        messages[task_start..]
            .iter()
            .filter(|message| {
                Self::is_user_authored_task_message(message)
                    || message.message_subtype.as_deref() == Some("approved_plan")
            })
            .filter_map(|message| message.id)
            .collect()
    }

    pub fn current_token_estimate(&self) -> usize {
        (self
            .ai_context_messages
            .iter()
            .map(Self::estimate_context_message_tokens)
            .sum::<f64>()
            + self.request_overhead_tokens)
            .round() as usize
    }

    pub fn needs_pressure_compression(&self) -> bool {
        let input_budget = self.max_tokens.saturating_sub(self.output_reserve_tokens);
        self.current_token_estimate() as f64
            > input_budget as f64 * CONTEXT_PRESSURE_COMPRESSION_THRESHOLD
    }

    fn pressure_fixed_anchor_message_ids(messages: &[WorkflowMessage]) -> HashSet<i64> {
        let mut anchors = Self::active_task_anchor_message_ids(messages);
        anchors.extend(Self::permanent_user_anchor_message_ids(messages));
        anchors
    }

    fn pressure_todo_anchor_tokens(&self) -> f64 {
        match self.main_store.get_todo_list_for_workflow(&self.session_id) {
            Ok(todos) => crate::ccproxy::utils::token_estimator::estimate_tokens(
                &Self::render_authoritative_todo_list(&todos),
            ),
            Err(error) => crate::ccproxy::utils::token_estimator::estimate_tokens(&format!(
                "<CURRENT_TODO_LIST authoritative=\"unavailable\">\nUnable to read the authoritative todo list for this call: {}\n</CURRENT_TODO_LIST>",
                error
            )),
        }
    }

    fn pressure_fixed_anchor_tokens(&self, anchor_ids: &HashSet<i64>) -> f64 {
        self.messages
            .iter()
            .filter(|message| message.id.is_some_and(|id| anchor_ids.contains(&id)))
            .map(Self::estimate_workflow_message_tokens)
            .sum()
    }

    pub(crate) fn pressure_handoff_reserve_tokens(&self) -> f64 {
        let prior_summary_tokens = Self::latest_summary_message(&self.messages)
            .map(Self::estimate_workflow_message_tokens)
            .unwrap_or(0.0);
        let minimum_reserve = (self.max_tokens as f64 * 0.08).max(512.0);
        let maximum_reserve = (self.max_tokens as f64 * 0.25).max(minimum_reserve);
        // Grow from the actual previous handoff, but require it to decay when it would
        // otherwise consume more than one quarter of the model context.
        minimum_reserve
            .max((prior_summary_tokens * 1.25).ceil())
            .min(maximum_reserve)
    }

    fn pressure_retained_raw_tail_budget(&self) -> f64 {
        let fixed_anchor_ids = Self::pressure_fixed_anchor_message_ids(&self.messages);
        let fixed_anchor_tokens = self.pressure_fixed_anchor_tokens(&fixed_anchor_ids);
        let todo_anchor_tokens = self.pressure_todo_anchor_tokens();
        let expected_handoff_tokens = self.pressure_handoff_reserve_tokens();
        let target_tail_tokens = self.max_tokens.saturating_sub(self.output_reserve_tokens) as f64
            * CONTEXT_PRESSURE_RETAINED_TOKEN_RATIO
            - self.request_overhead_tokens;
        (target_tail_tokens - fixed_anchor_tokens - todo_anchor_tokens - expected_handoff_tokens)
            .max(0.0)
    }

    fn build_compression_candidate_preserving_latest_completion(
        &self,
        minimum_completions_after_summary: usize,
        enforce_pressure_budget: bool,
    ) -> Option<(Vec<WorkflowMessage>, i64)> {
        let compressed_until_message_id =
            Self::latest_summary_boundary_id(&self.messages).unwrap_or(0);

        let completion_indices: Vec<usize> = self
            .messages
            .iter()
            .enumerate()
            .filter(|(_, message)| {
                Self::is_successful_completion_message(message)
                    && message
                        .id
                        .is_some_and(|id| id > compressed_until_message_id)
            })
            .map(|(idx, _)| idx)
            .collect();

        if completion_indices.len() < minimum_completions_after_summary {
            return None;
        }

        let first_eligible_completion_idx = if enforce_pressure_budget {
            *completion_indices.first()?
        } else {
            *completion_indices.get(completion_indices.len().saturating_sub(2))?
        };
        let latest_completion_idx = *completion_indices.last()?;

        if latest_completion_idx <= first_eligible_completion_idx {
            return None;
        }

        if self
            .messages
            .len()
            .saturating_sub(latest_completion_idx + 1)
            == 0
        {
            return None;
        }

        let start_idx = Self::latest_summary_index(&self.messages).unwrap_or(0);
        let retained_raw_tail_budget =
            enforce_pressure_budget.then(|| self.pressure_retained_raw_tail_budget());
        let mut fallback_completion_idx = None;
        let mut budgeted_completion_idx = None;
        for completion_idx in completion_indices[..completion_indices.len().saturating_sub(1)]
            .iter()
            .copied()
            .filter(|idx| *idx >= first_eligible_completion_idx)
        {
            if start_idx > completion_idx
                || !Self::is_safe_pressure_compression_boundary(&self.messages, completion_idx)
            {
                continue;
            }
            fallback_completion_idx.get_or_insert(completion_idx);
            let retained_tail_tokens = self.messages[completion_idx + 1..]
                .iter()
                .map(Self::estimate_workflow_message_tokens)
                .sum::<f64>();
            if retained_raw_tail_budget.is_some_and(|budget| retained_tail_tokens <= budget) {
                budgeted_completion_idx.get_or_insert(completion_idx);
            }
        }
        let target_completion_idx = if enforce_pressure_budget {
            budgeted_completion_idx?
        } else {
            fallback_completion_idx?
        };
        let compressed_until_id = self.messages[target_completion_idx].id?;
        let retained_tail_tokens = self.messages[target_completion_idx + 1..]
            .iter()
            .map(Self::estimate_workflow_message_tokens)
            .sum::<f64>();
        if let Some(retained_raw_tail_budget) = retained_raw_tail_budget {
            log::info!(
                "[Workflow][session={}][phase=compression] completed_task_pressure_budget raw_tail={} raw_tail_budget={} boundary={}",
                self.session_id,
                retained_tail_tokens.ceil(),
                retained_raw_tail_budget.ceil(),
                compressed_until_id
            );
        }

        Some((
            self.messages[start_idx..=target_completion_idx].to_vec(),
            compressed_until_id,
        ))
    }

    pub(crate) fn render_authoritative_todo_list(todos: &[serde_json::Value]) -> String {
        let items = todos
            .iter()
            .map(|todo| {
                let id = todo
                    .get("id")
                    .and_then(|value| value.as_str())
                    .unwrap_or("?");
                let subject = todo
                    .get("subject")
                    .and_then(|value| value.as_str())
                    .unwrap_or("Untitled");
                let status = todo
                    .get("status")
                    .and_then(|value| value.as_str())
                    .unwrap_or("unknown");
                let description = if matches!(status, "pending" | "in_progress") {
                    todo.get("description")
                        .and_then(|value| value.as_str())
                        .map(|value| {
                            format!(
                                " description={}",
                                value
                                    .chars()
                                    .take(300)
                                    .collect::<String>()
                                    .replace(['\r', '\n'], " ")
                            )
                        })
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                format!(
                    "- id={} status={} subject={}{}",
                    id, status, subject, description
                )
            })
            .collect::<Vec<_>>();
        let body = if items.is_empty() {
            "(empty)".to_string()
        } else {
            items.join("\n")
        };
        format!(
            "<CURRENT_TODO_LIST authoritative=\"true\">\n{}\n</CURRENT_TODO_LIST>",
            body
        )
    }

    fn is_file_mutation_message(message: &WorkflowMessage) -> bool {
        matches!(
            message
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("tool_name"))
                .and_then(|tool_name| tool_name.as_str()),
            Some(
                crate::tools::TOOL_EDIT_FILE
                    | crate::tools::TOOL_WRITE_FILE
                    | crate::tools::TOOL_PLAN_NOTE
            )
        )
    }

    fn bounded_projection_preview(content: &str) -> String {
        let char_count = content.chars().count();
        if char_count <= UNREFERENCED_CONTEXT_CONTENT_CHAR_LIMIT {
            return content.to_string();
        }

        let head_limit = UNREFERENCED_CONTEXT_CONTENT_CHAR_LIMIT * 2 / 3;
        let tail_limit = UNREFERENCED_CONTEXT_CONTENT_CHAR_LIMIT - head_limit;
        let head = content.chars().take(head_limit).collect::<String>();
        let tail = content
            .chars()
            .rev()
            .take(tail_limit)
            .collect::<String>()
            .chars()
            .rev()
            .collect::<String>();
        format!(
            "{head}\n\n<CONTEXT_PROJECTION_TRUNCATED omitted_chars=\"{}\">\nThis historical observation exceeded the AI context safety limit. Preserve tool-call protocol and inspect a saved output reference, a narrower query, or the affected workspace file when omitted detail is required.\n</CONTEXT_PROJECTION_TRUNCATED>\n\n{tail}",
            char_count.saturating_sub(UNREFERENCED_CONTEXT_CONTENT_CHAR_LIMIT)
        )
    }

    fn estimate_workflow_message_tokens(message: &WorkflowMessage) -> f64 {
        let mut total = crate::ccproxy::utils::token_estimator::estimate_tokens(
            &Self::content_for_context_projection(message),
        );

        if let Some(reasoning) = message.reasoning.as_deref() {
            total += crate::ccproxy::utils::token_estimator::estimate_tokens(reasoning);
        }

        total
    }

    fn is_complete_tool_call_batch_at(messages: &[WorkflowMessage], boundary_idx: usize) -> bool {
        let Some(boundary_message) = messages.get(boundary_idx) else {
            return false;
        };
        if boundary_message.role != "tool" {
            return false;
        }

        let Some(assistant_idx) = (0..boundary_idx)
            .rev()
            .find(|index| messages[*index].role == "assistant")
        else {
            return true;
        };

        let Some(tool_calls) = messages[assistant_idx]
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("tool_calls"))
        else {
            return true;
        };
        let Some(tool_calls) = tool_calls.as_array() else {
            return false;
        };
        if tool_calls.is_empty() {
            return true;
        }
        let mut assistant_tool_call_ids = HashSet::with_capacity(tool_calls.len());
        for tool_call in tool_calls {
            let Some(tool_call_id) = tool_call
                .get("id")
                .and_then(|value| value.as_str())
                .or_else(|| {
                    tool_call
                        .get("tool_call_id")
                        .and_then(|value| value.as_str())
                })
                .map(str::trim)
                .filter(|tool_call_id| !tool_call_id.is_empty())
            else {
                // Without an ID we cannot prove that the retained tail contains every result.
                return false;
            };
            assistant_tool_call_ids.insert(tool_call_id.to_string());
        }

        let resolved_tool_call_ids = messages[assistant_idx + 1..=boundary_idx]
            .iter()
            .filter(|message| message.role == "tool")
            .filter_map(|message| {
                message
                    .metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("tool_call_id"))
                    .and_then(|value| value.as_str())
            })
            .collect::<HashSet<_>>();

        assistant_tool_call_ids
            .iter()
            .all(|tool_call_id| resolved_tool_call_ids.contains(tool_call_id.as_str()))
    }

    fn is_safe_pressure_compression_boundary(
        messages: &[WorkflowMessage],
        boundary_idx: usize,
    ) -> bool {
        let Some(message) = messages.get(boundary_idx) else {
            return false;
        };
        if message.role == "tool" {
            let metadata = message.metadata.as_ref();
            let approval_status = metadata
                .and_then(|metadata| metadata.get("approval_status"))
                .and_then(|status| status.as_str());
            let execution_status = metadata
                .and_then(|metadata| metadata.get("execution_status"))
                .and_then(|status| status.as_str());

            return Self::is_complete_tool_call_batch_at(messages, boundary_idx)
                && approval_status != Some("pending")
                && matches!(
                    execution_status,
                    None | Some("completed" | "failed" | "rejected" | "interrupted")
                );
        }

        message.role == "assistant"
            && message
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("tool_calls"))
                .is_none_or(|tool_calls| tool_calls.as_array().is_some_and(Vec::is_empty))
    }

    fn build_active_task_pressure_compression_candidate(
        &self,
    ) -> Option<(Vec<WorkflowMessage>, i64)> {
        let latest_completion_idx = Self::latest_successful_completion_index(&self.messages);
        if latest_completion_idx.is_some_and(|index| index + 1 == self.messages.len()) {
            return None;
        }

        let start_idx = Self::latest_summary_index(&self.messages).unwrap_or(0);
        let fixed_anchor_ids = Self::pressure_fixed_anchor_message_ids(&self.messages);
        let fixed_anchor_tokens = self.pressure_fixed_anchor_tokens(&fixed_anchor_ids);
        let todo_anchor_tokens = self.pressure_todo_anchor_tokens();
        // Reserve space for the actual prior handoff size plus growth in newly retained evidence.
        let expected_handoff_tokens = self.pressure_handoff_reserve_tokens();
        let target_tail_tokens = self.max_tokens as f64 * CONTEXT_PRESSURE_RETAINED_TOKEN_RATIO;
        let retained_token_budget = (target_tail_tokens
            - fixed_anchor_tokens
            - todo_anchor_tokens
            - expected_handoff_tokens)
            .max(0.0);
        if fixed_anchor_tokens + todo_anchor_tokens + expected_handoff_tokens > target_tail_tokens {
            log::warn!(
                "[Workflow][session={}][phase=compression] fixed_anchor_budget_exceeded anchors={} todo_anchor={} expected_handoff={} target_tail={}; no pressure boundary will be selected until the projection has a safe fitting boundary",
                self.session_id,
                fixed_anchor_tokens.ceil(),
                todo_anchor_tokens.ceil(),
                expected_handoff_tokens,
                target_tail_tokens.ceil()
            );
        }
        let mut retained_tokens = 0.0;
        let mut candidate_boundary_idx = None;

        for index in (start_idx + 1..self.messages.len()).rev() {
            retained_tokens += Self::estimate_workflow_message_tokens(&self.messages[index]);
            let boundary_idx = index.saturating_sub(1);
            if boundary_idx >= start_idx
                && Self::is_safe_pressure_compression_boundary(&self.messages, boundary_idx)
            {
                if retained_tokens <= retained_token_budget {
                    candidate_boundary_idx = Some(boundary_idx);
                }
            }
        }

        let boundary_idx = match candidate_boundary_idx {
            Some(boundary_idx) => boundary_idx,
            None => {
                log::info!(
                    "[Workflow][session={}][phase=compression] pressure_tail_over_budget raw_tail_budget={}; deferring checkpoint until the bounded projection has a safe fitting boundary",
                    self.session_id,
                    retained_token_budget.ceil()
                );
                return None;
            }
        };
        let compressed_until_id = self.messages[boundary_idx].id?;
        let selected_tail_tokens = self.messages[boundary_idx + 1..]
            .iter()
            .map(Self::estimate_workflow_message_tokens)
            .sum::<f64>();
        log::info!(
            "[Workflow][session={}][phase=compression] pressure_budget anchors={} todo_anchor={} expected_handoff={} raw_tail={} raw_tail_budget={} boundary={}",
            self.session_id,
            fixed_anchor_tokens.ceil(),
            todo_anchor_tokens.ceil(),
            expected_handoff_tokens,
            selected_tail_tokens.ceil(),
            retained_token_budget.ceil(),
            compressed_until_id
        );
        let mut candidate = self.messages[..start_idx]
            .iter()
            .filter(|message| message.id.is_some_and(|id| fixed_anchor_ids.contains(&id)))
            .cloned()
            .collect::<Vec<_>>();
        candidate.extend(self.messages[start_idx..=boundary_idx].iter().cloned());
        Some((candidate, compressed_until_id))
    }

    pub fn build_pressure_compression_candidate(&self) -> Option<(Vec<WorkflowMessage>, i64)> {
        self.build_compression_candidate_preserving_latest_completion(2, true)
            .or_else(|| self.build_active_task_pressure_compression_candidate())
    }

    /// Manual compression is allowed for a stopped workflow, including one whose latest safe
    /// boundary is the successful completion observation. It intentionally does not apply the
    /// live-tail retention rule because no active task is being resumed in this operation.
    pub fn build_manual_compression_candidate(&self) -> Option<(Vec<WorkflowMessage>, i64)> {
        let compressed_until_message_id =
            Self::latest_summary_boundary_id(&self.messages).unwrap_or(0);
        let start_idx = Self::latest_summary_index(&self.messages).unwrap_or(0);
        let boundary_idx = (start_idx + 1..self.messages.len()).rev().find(|index| {
            self.messages[*index]
                .id
                .is_some_and(|id| id > compressed_until_message_id)
                && Self::is_safe_pressure_compression_boundary(&self.messages, *index)
        })?;
        let compressed_until_id = self.messages[boundary_idx].id?;

        Some((
            self.messages[start_idx..=boundary_idx].to_vec(),
            compressed_until_id,
        ))
    }

    pub fn build_task_boundary_compression_candidate(&self) -> Option<(Vec<WorkflowMessage>, i64)> {
        self.build_compression_candidate_preserving_latest_completion(3, false)
    }

    /// Test-only compatibility wrapper for blocking compression expectations.
    #[cfg(test)]
    pub fn build_blocking_compression_candidate(&self) -> Option<(Vec<WorkflowMessage>, i64)> {
        self.build_pressure_compression_candidate()
    }

    /// Test-only compatibility wrapper for rollup compression expectations.
    #[cfg(test)]
    pub fn build_rollup_compression_candidate(&self) -> Option<(Vec<WorkflowMessage>, i64)> {
        self.build_task_boundary_compression_candidate()
    }

    pub fn new(
        session_id: String,
        main_store: Arc<MainStore>,
        max_tokens: usize,
        tsid_generator: Arc<TsidGenerator>,
    ) -> Self {
        Self {
            session_id,
            main_store,
            max_tokens,
            output_reserve_tokens: 0,
            request_overhead_tokens: 0.0,
            messages: Vec::new(),
            ai_context_messages: Vec::new(),
            current_segment_id: 1,
            tsid_generator,
            semaphore: Arc::new(Semaphore::new(3)), // Restore to 3 concurrent calls
        }
    }

    /// Rebuilds the runtime projection from the durable transcript after the last manual clear.
    pub async fn load_history(&mut self) -> Result<(), WorkflowEngineError> {
        let (messages, execution_context) = {
            let store = self.main_store.as_ref();
            (
                store.get_workflow_context_history(&self.session_id)?,
                store.get_execution_context(&self.session_id)?,
            )
        };
        self.messages = Self::rebuild_compacted_messages(&messages, self.max_tokens);
        let transcript_segment_id = self
            .messages
            .iter()
            .map(|message| message.segment_id)
            .max()
            .unwrap_or(1);
        let recovery_segment_id = execution_context
            .as_ref()
            .map(|ctx| ctx.current_segment_id)
            .unwrap_or(1);
        self.current_segment_id = transcript_segment_id.max(recovery_segment_id).max(1);
        self.rebuild_context_projection_from_runtime_messages(false, true)
            .await?;

        Ok(())
    }

    fn merge_attached_context(content: &str, attached_context: Option<&str>) -> String {
        match attached_context {
            Some(attached) if !attached.is_empty() => format!("{}\n\n{}", content, attached),
            _ => content.to_string(),
        }
    }

    pub(crate) fn content_for_context_projection(message: &WorkflowMessage) -> String {
        if message.role == "tool" {
            if let Some(llm_content) = message
                .metadata
                .as_ref()
                .and_then(|meta| meta.get("llm_content"))
                .and_then(|value| value.as_str())
            {
                if !Self::is_file_mutation_message(message) {
                    return Self::bounded_projection_preview(llm_content);
                }
                return llm_content.to_string();
            }
        }

        if let Some(reference) =
            super::user_context::reference_from_metadata(message.metadata.as_ref())
        {
            return reference.projection_content(&message.message);
        }

        let merged =
            Self::merge_attached_context(&message.message, message.attached_context.as_deref());
        if message.role != "user"
            && !Self::is_summary_message(message)
            && !Self::is_file_mutation_message(message)
        {
            return Self::bounded_projection_preview(&merged);
        }
        merged
    }

    fn compression_summary_context_projection(content: &str) -> String {
        format!(
            "<CONTEXT_HANDOFF_PRECEDENCE>\nThis checkpoint describes only the compression boundary. The following raw-tail messages and fixed todo snapshot are newer authority. Do not continue, verify, or repeat a boundary-open item until checking whether later context has resolved or superseded it.\n</CONTEXT_HANDOFF_PRECEDENCE>\n\n{content}"
        )
    }

    fn compression_todo_observation(todos: &[serde_json::Value]) -> String {
        format!(
            "<SYSTEM_REMINDER>\nThis is the durable todo snapshot captured when the prior context was compressed. It is authoritative for that compression boundary; later context may have resolved or superseded it.\n\n{}\n</SYSTEM_REMINDER>",
            Self::render_authoritative_todo_list(todos)
        )
    }

    fn approved_plan_context_projection(message: &WorkflowMessage) -> String {
        let metadata = message.metadata.as_ref();
        let plan = metadata
            .and_then(|meta| meta.get("plan_content"))
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let todos = metadata
            .and_then(|meta| meta.get("todo_content"))
            .and_then(|value| value.as_str())
            .unwrap_or("[]");
        let todo_scope = metadata
            .and_then(|meta| meta.get("todo_scope"))
            .and_then(|value| value.as_str());
        let acceptance_contract = metadata
            .and_then(|meta| meta.get("acceptance_contract"))
            .map(|value| serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string()));
        let acceptance_contract = acceptance_contract
            .map(|contract| {
                format!(
                    "\n<acceptance_contract>\n{}\n</acceptance_contract>",
                    contract
                )
            })
            .unwrap_or_default();

        let plan_file = metadata
            .and_then(|meta| meta.get("plan_file"))
            .and_then(|value| value.as_str())
            .map(|path| format!("\n<plan_file>\n{path}\n</plan_file>"))
            .unwrap_or_default();

        if todo_scope == Some("pre_approval") {
            format!(
                "# APPROVED EXECUTION PLAN\n<approved_plan>\n{}\n</approved_plan>{}{}\n\n<SYSTEM_REMINDER>{}</SYSTEM_REMINDER>",
                plan,
                plan_file,
                acceptance_contract,
                super::prompts::APPROVED_PLAN_EXECUTION_REMINDER
            )
        } else {
            format!(
                "# APPROVED EXECUTION PLAN\n<approved_plan>\n{}\n</approved_plan>{}{}\n<current_todo_list>\n{}\n</current_todo_list>",
                plan, plan_file, acceptance_contract, todos
            )
        }
    }

    fn llm_visibility(
        metadata: Option<&serde_json::Value>,
    ) -> Option<RuntimeObservationLlmVisibility> {
        metadata
            .and_then(|meta| meta.get("llm_visibility"))
            .and_then(|value| serde_json::from_value(value.clone()).ok())
    }

    fn latest_tool_message_index(source_messages: &[WorkflowMessage]) -> HashMap<String, usize> {
        source_messages
            .iter()
            .enumerate()
            .filter_map(|(idx, message)| {
                let tool_call_id = message
                    .metadata
                    .as_ref()
                    .and_then(|meta| meta.get("tool_call_id").and_then(|value| value.as_str()))?;
                (message.role == "tool").then_some((tool_call_id.to_string(), idx))
            })
            .collect()
    }

    fn should_preserve_unpaired_tool_projection(
        _role: &str,
        _metadata: Option<&serde_json::Value>,
        _is_error: bool,
    ) -> bool {
        // A provider function-output item is invalid without the assistant function call it
        // resolves. `llm_content` changes the rendered content, not that protocol invariant.
        false
    }

    fn is_transient_runtime_reminder(message: &WorkflowMessage) -> bool {
        if message.role == "tool" {
            return false;
        }

        let typed_transient = matches!(
            runtime_observation_type(message.metadata.as_ref()),
            Some(
                RuntimeObservationType::NoToolCall
                    | RuntimeObservationType::InvalidToolCall
                    | RuntimeObservationType::LoopDetected
                    | RuntimeObservationType::GenericReminder
            )
        );
        if typed_transient {
            return true;
        }

        // Compatibility only: old builds persisted this request-local instruction as a
        // user observation. It must never become completion state during context rebuild.
        message.role == "user"
            && message.message.contains("<SYSTEM_REMINDER>")
            && message.message.contains("completion report draft")
            && message.message.contains("complete_workflow")
    }

    fn should_project_message_for_llm(
        message: &WorkflowMessage,
        idx: usize,
        latest_tool_message_index: &HashMap<String, usize>,
    ) -> bool {
        if message.role == "system" {
            return true;
        }

        if Self::is_transient_runtime_reminder(message) {
            return false;
        }

        if is_runtime_observation(message.metadata.as_ref())
            && Self::llm_visibility(message.metadata.as_ref())
                == Some(RuntimeObservationLlmVisibility::Hide)
        {
            return false;
        }

        if message.role != "tool" {
            return true;
        }

        let Some(tool_call_id) = message
            .metadata
            .as_ref()
            .and_then(|meta| meta.get("tool_call_id").and_then(|value| value.as_str()))
        else {
            return Self::should_preserve_unpaired_tool_projection(
                &message.role,
                message.metadata.as_ref(),
                message.is_error,
            );
        };

        latest_tool_message_index
            .get(tool_call_id)
            .is_none_or(|latest_idx| *latest_idx == idx)
    }

    fn tool_call_ids_from_message(message: &WorkflowAiContextMessage) -> HashSet<String> {
        message
            .metadata
            .as_ref()
            .and_then(|meta| meta.get("tool_calls"))
            .and_then(|tool_calls| tool_calls.as_array())
            .map(|tool_calls| {
                tool_calls
                    .iter()
                    .filter_map(|tool_call| {
                        tool_call
                            .get("id")
                            .and_then(|value| value.as_str())
                            .or_else(|| {
                                tool_call
                                    .get("tool_call_id")
                                    .and_then(|value| value.as_str())
                            })
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn protocol_safe_context_projection(
        projected: Vec<WorkflowAiContextMessage>,
    ) -> Vec<WorkflowAiContextMessage> {
        let mut protocol_safe = Vec::with_capacity(projected.len());
        let mut pending_tool_call_ids: Option<HashSet<String>> = None;
        let mut resolved_tool_call_ids: HashSet<String> = HashSet::new();
        let mut pending_assistant_index: Option<usize> = None;

        fn finalize_pending_tool_calls(
            projected: &mut Vec<WorkflowAiContextMessage>,
            assistant_index: usize,
            resolved_tool_call_ids: &HashSet<String>,
        ) {
            let Some(message) = projected.get_mut(assistant_index) else {
                return;
            };

            if let Some(tool_calls) = message
                .metadata
                .as_mut()
                .and_then(|value| value.as_object_mut())
                .and_then(|meta| meta.get_mut("tool_calls"))
                .and_then(|value| value.as_array_mut())
            {
                tool_calls.retain(|tool_call| {
                    tool_call
                        .get("id")
                        .and_then(|value| value.as_str())
                        .or_else(|| {
                            tool_call
                                .get("tool_call_id")
                                .and_then(|value| value.as_str())
                        })
                        .is_some_and(|tool_call_id| resolved_tool_call_ids.contains(tool_call_id))
                });
            }

            let remove_tool_calls = message
                .metadata
                .as_ref()
                .and_then(|meta| meta.get("tool_calls"))
                .and_then(|value| value.as_array())
                .is_none_or(|calls| calls.is_empty());
            if remove_tool_calls {
                if let Some(meta) = message
                    .metadata
                    .as_mut()
                    .and_then(|value| value.as_object_mut())
                {
                    meta.remove("tool_calls");
                }
            }

            let has_tool_calls = message
                .metadata
                .as_ref()
                .and_then(|meta| meta.get("tool_calls"))
                .and_then(|value| value.as_array())
                .is_some_and(|calls| !calls.is_empty());
            let has_content = !message.message.trim().is_empty();
            let has_reasoning = message
                .reasoning
                .as_ref()
                .is_some_and(|reasoning| !reasoning.trim().is_empty());

            if !has_tool_calls && !has_content && !has_reasoning {
                projected.remove(assistant_index);
            }
        }

        for message in projected {
            match message.role.as_str() {
                "assistant" => {
                    if pending_tool_call_ids.take().is_some() {
                        if let Some(assistant_index) = pending_assistant_index.take() {
                            finalize_pending_tool_calls(
                                &mut protocol_safe,
                                assistant_index,
                                &resolved_tool_call_ids,
                            );
                        }
                    }

                    let tool_call_ids = Self::tool_call_ids_from_message(&message);
                    pending_assistant_index = None;
                    resolved_tool_call_ids.clear();
                    pending_tool_call_ids = (!tool_call_ids.is_empty()).then(|| {
                        pending_assistant_index = Some(protocol_safe.len());
                        tool_call_ids
                    });
                    protocol_safe.push(message);
                }
                "tool" => {
                    let Some(tool_call_id) = message
                        .metadata
                        .as_ref()
                        .and_then(|meta| meta.get("tool_call_id").and_then(|value| value.as_str()))
                        .map(str::to_string)
                    else {
                        if Self::should_preserve_unpaired_tool_projection(
                            &message.role,
                            message.metadata.as_ref(),
                            false,
                        ) {
                            protocol_safe.push(message);
                        }
                        continue;
                    };

                    let Some(open_tool_calls) = pending_tool_call_ids.as_mut() else {
                        if Self::should_preserve_unpaired_tool_projection(
                            &message.role,
                            message.metadata.as_ref(),
                            false,
                        ) {
                            protocol_safe.push(message);
                        }
                        continue;
                    };

                    if !open_tool_calls.remove(&tool_call_id) {
                        if Self::should_preserve_unpaired_tool_projection(
                            &message.role,
                            message.metadata.as_ref(),
                            false,
                        ) {
                            protocol_safe.push(message);
                        }
                        continue;
                    }

                    resolved_tool_call_ids.insert(tool_call_id.clone());
                    protocol_safe.push(message);

                    if open_tool_calls.is_empty() {
                        pending_tool_call_ids = None;
                        resolved_tool_call_ids.clear();
                        pending_assistant_index = None;
                    }
                }
                _ => {
                    if pending_tool_call_ids.take().is_some() {
                        if let Some(assistant_index) = pending_assistant_index.take() {
                            finalize_pending_tool_calls(
                                &mut protocol_safe,
                                assistant_index,
                                &resolved_tool_call_ids,
                            );
                        }
                    }

                    pending_tool_call_ids = None;
                    resolved_tool_call_ids.clear();
                    protocol_safe.push(message);
                }
            }
        }

        if pending_tool_call_ids.take().is_some() {
            if let Some(assistant_index) = pending_assistant_index.take() {
                finalize_pending_tool_calls(
                    &mut protocol_safe,
                    assistant_index,
                    &resolved_tool_call_ids,
                );
            }
        }

        protocol_safe
    }

    fn projection_source_messages(&self) -> Vec<WorkflowMessage> {
        let start_index = Self::latest_manual_clear_context_index(&self.messages)
            .map(|index| index + 1)
            .unwrap_or(0);
        let scoped_messages = &self.messages[start_index..];

        if let Some(execution_handoff) = Self::approved_plan_execution_projection(scoped_messages) {
            return execution_handoff;
        }

        let Some(summary_idx) = Self::latest_summary_index(scoped_messages) else {
            return scoped_messages.to_vec();
        };

        let user_anchors = scoped_messages[..summary_idx]
            .iter()
            .filter(|message| Self::is_user_authored_task_message(message))
            .cloned()
            .collect::<Vec<_>>();
        let summary = scoped_messages[summary_idx].clone();
        let Some(compressed_until_message_id) = summary
            .metadata
            .as_ref()
            .and_then(|meta| meta.get("compressed_until_message_id"))
            .and_then(|value| value.as_i64())
        else {
            let mut projection = user_anchors;
            projection.push(summary);
            projection.extend(scoped_messages[summary_idx + 1..].iter().cloned());
            return projection;
        };

        let task_goal = scoped_messages
            .iter()
            .rev()
            .find(|message| {
                message.message_subtype.as_deref() == Some("current_task_goal")
                    && message
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata.get("data"))
                        .and_then(|data| data.get("compressed_until_message_id"))
                        .and_then(serde_json::Value::as_i64)
                        == Some(compressed_until_message_id)
            })
            .cloned();
        let tail_messages = scoped_messages
            .iter()
            .filter(|message| {
                !Self::is_summary_message(message)
                    && message
                        .id
                        .is_some_and(|id| id > compressed_until_message_id)
                    && !matches!(
                        message.message_subtype.as_deref(),
                        Some(
                            "current_task_goal"
                                | "current_task_user_context"
                                | "effective_task_objective"
                        )
                    )
            })
            .cloned()
            .collect::<Vec<_>>();

        let completion_indices_after_summary = tail_messages
            .iter()
            .enumerate()
            .filter_map(|(idx, message)| {
                Self::is_successful_completion_message(message).then_some(idx)
            })
            .collect::<Vec<_>>();

        let retained_start = completion_indices_after_summary
            .iter()
            .rev()
            .nth(1)
            .map(|index| index + 1)
            .unwrap_or(0);

        let mut projection = task_goal.into_iter().collect::<Vec<_>>();
        if projection.is_empty() {
            projection = user_anchors;
        }
        projection.push(summary);
        projection.extend(tail_messages[retained_start..].iter().cloned());
        projection
    }

    fn approved_plan_execution_projection(
        scoped_messages: &[WorkflowMessage],
    ) -> Option<Vec<WorkflowMessage>> {
        let task_start = Self::latest_successful_completion_index(scoped_messages)
            .map(|index| index + 1)
            .unwrap_or(0);
        let current_task = &scoped_messages[task_start..];
        let approved_plan_index = current_task
            .iter()
            .rposition(|message| message.message_subtype.as_deref() == Some("approved_plan"))?;

        let mut projection = scoped_messages[..task_start]
            .iter()
            .rev()
            .find(|message| Self::is_compression_summary_message(message))
            .cloned()
            .into_iter()
            .collect::<Vec<_>>();
        projection.push(current_task[approved_plan_index].clone());

        projection.extend(
            current_task[approved_plan_index + 1..]
                .iter()
                .filter(|message| {
                    !(message.role == "tool"
                        && message
                            .metadata
                            .as_ref()
                            .and_then(|metadata| metadata.get("tool_name"))
                            .and_then(|value| value.as_str())
                            == Some(crate::tools::TOOL_SUBMIT_PLAN))
                })
                .cloned(),
        );
        Some(projection)
    }

    fn build_context_projection(
        &self,
        source_messages: &[WorkflowMessage],
        segment_id: i32,
    ) -> Vec<WorkflowAiContextMessage> {
        let mut projected = Vec::new();
        let latest_tool_message_index = Self::latest_tool_message_index(source_messages);

        for (idx, message) in source_messages.iter().enumerate() {
            if !Self::should_project_message_for_llm(message, idx, &latest_tool_message_index) {
                continue;
            }

            let merged_content = Self::content_for_context_projection(message);
            let mut final_content = if message.message_subtype.as_deref() == Some("approved_plan") {
                Self::approved_plan_context_projection(message)
            } else if Self::is_compression_summary_message(message) {
                Self::compression_summary_context_projection(&merged_content)
            } else if Self::is_user_authored_task_message(message)
                && !projected.iter().any(|existing: &WorkflowAiContextMessage| {
                    existing.message_subtype.as_deref() != Some("approved_plan")
                        && existing.role == "user"
                })
            {
                format!("<user_query>\n{}\n</user_query>", merged_content)
            } else {
                merged_content
            };
            // Static language directive from the durable detected-language
            // metadata of the fresh-conversation user input.
            if let Some(language) = Self::detected_language_from_metadata(message.metadata.as_ref())
            {
                final_content.push('\n');
                final_content.push_str(&Self::language_directive_reminder(&language));
            }

            projected.push(WorkflowAiContextMessage {
                id: None,
                session_id: self.session_id.clone(),
                segment_id,
                role: if message.message_subtype.as_deref() == Some("approved_plan")
                    || Self::is_compression_summary_message(message)
                {
                    "user".to_string()
                } else {
                    message.role.clone()
                },
                message: final_content,
                reasoning: message.reasoning.clone(),
                message_kind: message.message_kind.clone(),
                message_subtype: message.message_subtype.clone(),
                metadata: message.metadata.clone(),
                source_message_id: message.id,
                created_at: None,
            });
        }

        Self::protocol_safe_context_projection(projected)
    }

    async fn rebuild_context_projection_from_runtime_messages(
        &mut self,
        increment_segment: bool,
        persist: bool,
    ) -> Result<(), WorkflowEngineError> {
        if increment_segment {
            self.current_segment_id += 1;
        }

        let segment_id = self.current_segment_id;
        let projection =
            self.build_context_projection(&self.projection_source_messages(), segment_id);
        self.ai_context_messages.clear();

        if persist {
            let store = self.main_store.as_ref();
            store.delete_workflow_ai_context_segment(&self.session_id, segment_id)?;
            for message in projection {
                let persisted = store.add_workflow_ai_context_message(&message)?;
                self.ai_context_messages.push(persisted);
            }
        } else {
            self.ai_context_messages = projection;
        }

        Ok(())
    }

    pub async fn begin_new_task_segment_from_runtime_projection(
        &mut self,
    ) -> Result<(), WorkflowEngineError> {
        self.rebuild_context_projection_from_runtime_messages(true, true)
            .await
    }

    pub async fn begin_manual_clear_context_segment(
        &mut self,
        step_index: i32,
    ) -> Result<(), WorkflowEngineError> {
        let previous_execution_context = {
            let store = self.main_store.as_ref();
            store.get_execution_context(&self.session_id)?
        };
        let previous_segment_id = self.current_segment_id;
        let previous_context_tokens = self.current_token_estimate();
        self.current_segment_id += 1;

        let msg_id = self
            .tsid_generator
            .generate_u64()
            .map_err(|e| WorkflowEngineError::General(e))?;
        let clear_boundary_id = self
            .messages
            .iter()
            .filter_map(|message| message.id)
            .max()
            .unwrap_or(0);
        let marker = WorkflowMessage {
            id: Some(msg_id as i64),
            session_id: self.session_id.clone(),
            role: "system".to_string(),
            message: String::new(),
            reasoning: None,
            message_kind: "summary".to_string(),
            message_subtype: Some("manual_clear_context".to_string()),
            segment_id: self.current_segment_id,
            source_event_type: None,
            metadata: Some(json!({
                "type": "summary",
                "subtype": "manual_clear_context",
                "compressed_until_message_id": clear_boundary_id,
                "previous_segment_id": previous_segment_id,
                "previous_context_tokens": previous_context_tokens,
                "previous_max_context_tokens": self.max_tokens,
                "previous_execution_context": previous_execution_context,
            })),
            attached_context: None,
            step_type: None,
            step_index,
            is_error: false,
            error_type: None,
            created_at: None,
        };

        let persisted_marker = {
            let store = self.main_store.as_ref();
            store.add_workflow_message(&marker)?
        };

        let mut all_messages = self.messages.clone();
        all_messages.push(persisted_marker.clone());
        self.messages = Self::rebuild_compacted_messages(&all_messages, self.max_tokens);
        self.rebuild_context_projection_from_runtime_messages(false, true)
            .await?;

        Ok(())
    }

    fn to_workflow_messages(messages: &[WorkflowAiContextMessage]) -> Vec<WorkflowMessage> {
        messages
            .iter()
            .map(|message| WorkflowMessage {
                id: message.id,
                session_id: message.session_id.clone(),
                role: message.role.clone(),
                message: message.message.clone(),
                reasoning: message.reasoning.clone(),
                message_kind: message.message_kind.clone(),
                message_subtype: message.message_subtype.clone(),
                segment_id: message.segment_id,
                source_event_type: None,
                metadata: message.metadata.clone(),
                attached_context: None,
                step_type: None,
                step_index: 0,
                is_error: false,
                error_type: None,
                created_at: message.created_at.clone(),
            })
            .collect()
    }

    pub async fn begin_execution_segment_from_approved_plan(
        &mut self,
    ) -> Result<(), WorkflowEngineError> {
        let has_current_user = self
            .messages_since_last_completion()
            .into_iter()
            .any(|message| {
                message.role == "user"
                    && message.step_type.as_deref() != Some("observe")
                    && (!message.message.trim().is_empty()
                        || message
                            .attached_context
                            .as_deref()
                            .is_some_and(|attached| !attached.trim().is_empty()))
            });
        if !has_current_user {
            return Err(WorkflowEngineError::General(
                "Cannot start execution segment without a current user query".to_string(),
            ));
        }

        let has_approved_plan = self
            .messages_since_last_completion()
            .into_iter()
            .rev()
            .any(|message| message.message_subtype.as_deref() == Some("approved_plan"));
        if !has_approved_plan {
            return Err(WorkflowEngineError::General(
                "Cannot start execution segment without an approved plan anchor".to_string(),
            ));
        }

        self.rebuild_context_projection_from_runtime_messages(true, true)
            .await
    }

    /// Adds a new message and persists it. Returns true if compression is needed.
    pub async fn add_message(
        &mut self,
        role: String,
        content: String,
        attached_context: Option<String>,
        reasoning: Option<String>,
        step_type: Option<StepType>,
        step_index: i32,
        is_error: bool,
        error_type: Option<String>,
        metadata: Option<serde_json::Value>,
    ) -> Result<(WorkflowMessage, bool), WorkflowEngineError> {
        let should_start_new_segment = role == "user"
            && step_type != Some(StepType::Observe)
            && !self
                .messages
                .last()
                .is_some_and(Self::is_manual_clear_context_message)
            && self
                .messages_since_last_completion()
                .into_iter()
                .all(|message| {
                    !(message.role == "user"
                        && message.step_type.as_deref() != Some("observe")
                        && !message.message.trim().is_empty())
                });
        if should_start_new_segment {
            self.rebuild_context_projection_from_runtime_messages(true, true)
                .await?;
        }

        let persisted = {
            let _permit = self
                .semaphore
                .acquire()
                .await
                .map_err(|e| WorkflowEngineError::General(e.to_string()))?;

            let msg_id = self
                .tsid_generator
                .generate_u64()
                .map_err(|e| WorkflowEngineError::General(e))?;
            let reasoning = Self::sanitize_reasoning_content(reasoning);
            let msg = WorkflowMessage {
                id: Some(msg_id as i64),
                session_id: self.session_id.clone(),
                role: role.clone(),
                message: content,
                reasoning,
                message_kind: "message".to_string(),
                message_subtype: None,
                segment_id: self.current_segment_id,
                source_event_type: None,
                metadata,
                attached_context,
                step_type: step_type.clone().map(|s| s.to_string()),
                step_index,
                is_error,
                error_type,
                created_at: None,
            }
            .normalize_classification();

            let runtime = {
                let store = self.main_store.as_ref();
                store.db_runtime()?
            };
            MainStore::add_workflow_message_with_runtime(runtime, msg).await?
        };

        self.messages.push(persisted.clone());

        self.rebuild_context_projection_from_runtime_messages(false, true)
            .await?;

        // Check if compression is needed.
        // The estimate carries the conversation plus the system-prompt/tool overhead of the
        // last request, and the budget subtracts the output tokens the provider reserves
        // against the same window, so the check reflects what the provider actually enforces.
        // Do not sum per-request usage.total_tokens across messages because those values
        // already include the full prompt history for each request and would double-count.
        Ok((persisted, self.needs_pressure_compression()))
    }

    pub async fn update_message_metadata(
        &mut self,
        message_id: i64,
        metadata: serde_json::Value,
    ) -> Result<(), WorkflowEngineError> {
        let store = self.main_store.as_ref();
        store.update_workflow_message_metadata(message_id, &metadata)?;
        if let Some(message) = self
            .messages
            .iter_mut()
            .find(|message| message.id == Some(message_id))
        {
            message.metadata = Some(metadata);
        }
        self.rebuild_context_projection_from_runtime_messages(false, true)
            .await
    }

    #[cfg(test)]
    pub async fn compress(
        &mut self,
        summary: String,
        step_index: i32,
        compressed_until_message_id: i64,
    ) -> Result<(), WorkflowEngineError> {
        self.compress_with_task_goal_state(summary, None, step_index, compressed_until_message_id)
            .await
    }

    pub async fn compress_with_task_goal_state(
        &mut self,
        summary: String,
        task_goal_state: Option<TaskGoalState>,
        step_index: i32,
        compressed_until_message_id: i64,
    ) -> Result<(), WorkflowEngineError> {
        let mut all_messages = self.messages.clone();
        if let Some(task_goal_state) = task_goal_state {
            let task_goal = self.current_task_goal_observation(
                task_goal_state,
                compressed_until_message_id,
                step_index,
            )?;
            let persisted_task_goal = {
                let store = self.main_store.as_ref();
                store.add_workflow_message(&task_goal)?
            };
            all_messages.push(persisted_task_goal);
        }

        let msg_id = self
            .tsid_generator
            .generate_u64()
            .map_err(|e| WorkflowEngineError::General(e))?;
        let summary_msg = WorkflowMessage {
            id: Some(msg_id as i64),
            session_id: self.session_id.clone(),
            role: "system".to_string(),
            message: format!("## Previous Context Snapshot\n{}", summary),
            reasoning: None,
            message_kind: "summary".to_string(),
            message_subtype: Some("compression".to_string()),
            segment_id: self.current_segment_id,
            source_event_type: None,
            metadata: Some(json!({
                "type": "summary",
                "compressed_until_message_id": compressed_until_message_id
            })),
            attached_context: None,
            step_type: None,
            step_index,
            is_error: false,
            error_type: None,
            created_at: None,
        };

        // Persist summary
        let persisted_summary = {
            let store = self.main_store.as_ref();
            store.add_workflow_message(&summary_msg)?
        };

        all_messages.push(persisted_summary.clone());

        match self.main_store.get_todo_list_for_workflow(&self.session_id) {
            Ok(todos) if !todos.is_empty() => {
                let todo_msg_id = self
                    .tsid_generator
                    .generate_u64()
                    .map_err(|e| WorkflowEngineError::General(e))?;
                let todo_snapshot = WorkflowMessage {
                    id: Some(todo_msg_id as i64),
                    session_id: self.session_id.clone(),
                    role: "user".to_string(),
                    message: Self::compression_todo_observation(&todos),
                    reasoning: None,
                    message_kind: MESSAGE_KIND_RUNTIME_OBSERVATION.to_string(),
                    message_subtype: Some("compression_todo_snapshot".to_string()),
                    segment_id: self.current_segment_id,
                    source_event_type: Some("compression_todo_snapshot".to_string()),
                    metadata: Some(runtime_observation_metadata(
                        RuntimeObservationType::CompressionTodoSnapshot,
                        json!({
                            "compressed_until_message_id": compressed_until_message_id,
                            "snapshot_version": 1,
                        }),
                    )),
                    attached_context: None,
                    step_type: Some("observe".to_string()),
                    step_index,
                    is_error: false,
                    error_type: None,
                    created_at: None,
                };

                match self.main_store.add_workflow_message(&todo_snapshot) {
                    Ok(persisted_todo_snapshot) => all_messages.push(persisted_todo_snapshot),
                    Err(error) => log::warn!(
                        "[Workflow][session={}][phase=compression] Failed to persist hidden todo snapshot after compression: {}",
                        self.session_id,
                        error
                    ),
                }
            }
            Ok(_) => {}
            Err(error) => log::warn!(
                "[Workflow][session={}][phase=compression] Skipping hidden todo snapshot because the authoritative todo list is unavailable: {}",
                self.session_id,
                error
            ),
        }

        self.messages = Self::rebuild_compacted_messages(&all_messages, self.max_tokens);

        self.rebuild_context_projection_from_runtime_messages(true, true)
            .await?;

        Ok(())
    }

    pub fn get_messages_for_llm(&self) -> Vec<WorkflowMessage> {
        Self::to_workflow_messages(&self.ai_context_messages)
            .into_iter()
            .filter(|message| !Self::is_transient_runtime_reminder(message))
            .collect()
    }

    /// Gets the initial user query for the session.
    pub fn get_initial_query(&self) -> String {
        self.messages
            .iter()
            .find(|m| m.role == "user")
            .map(|m| m.message.clone())
            .unwrap_or_default()
    }

    /// Returns all messages that belong to the current work segment after the last successful
    /// complete_workflow or the latest manual clear-context marker, whichever is later.
    pub fn messages_since_last_completion(&self) -> Vec<WorkflowMessage> {
        let completion_start = Self::latest_successful_completion_index(&self.messages)
            .map(|index| index + 1)
            .unwrap_or(0);
        let manual_clear_start = Self::latest_manual_clear_context_index(&self.messages)
            .map(|index| index + 1)
            .unwrap_or(0);
        let start_index = completion_start.max(manual_clear_start);
        self.messages.iter().skip(start_index).cloned().collect()
    }

    /// Uses durable tool-call metadata, not the compressed projection or assistant text.
    pub(crate) fn has_submitted_completion_for_current_task(messages: &[WorkflowMessage]) -> bool {
        messages
            .iter()
            .rev()
            .take_while(|message| {
                !Self::is_successful_completion_message(message)
                    && !Self::is_manual_clear_context_message(message)
            })
            .any(|message| {
                message.role == "assistant"
                    && message.metadata.as_ref()
                        .and_then(|meta| meta.get("tool_calls"))
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|calls| calls.iter().any(|call| {
                            call.get("function").unwrap_or(call).get("name")
                                .and_then(serde_json::Value::as_str) == Some(TOOL_COMPLETE_WORKFLOW)
                        }))
            })
    }

    /// Returns the first user request after the last successful complete_workflow.
    /// Falls back to the initial query if the current segment has no user message yet.
    pub fn current_user_request_since_last_completion(&self) -> String {
        self.messages_since_last_completion()
            .into_iter()
            .find(|message| {
                message.role == "user" && message.step_type.as_deref() != Some("observe")
            })
            .map(|message| message.message)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| self.get_initial_query())
    }

    #[cfg(test)]
    pub fn current_user_messages_since_last_completion(&self) -> Vec<WorkflowMessage> {
        self.messages_since_last_completion()
            .into_iter()
            .filter(|message| {
                message.role == "user"
                    && message.step_type.as_deref() != Some("observe")
                    && (!message.message.trim().is_empty()
                        || message
                            .attached_context
                            .as_ref()
                            .is_some_and(|value| !value.trim().is_empty())
                        || message.metadata.is_some())
            })
            .collect()
    }

    #[cfg(test)]
    pub fn current_approved_plan_since_last_completion(&self) -> Option<String> {
        self.messages_since_last_completion()
            .into_iter()
            .find(|message| message.message_subtype.as_deref() == Some("approved_plan"))
            .and_then(|message| {
                message
                    .metadata
                    .as_ref()
                    .and_then(|meta| meta.get("plan_content"))
                    .and_then(|value| value.as_str())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ContextManager, TASK_GOAL_LEDGER_PREVIEW_CHAR_LIMIT, TASK_GOAL_LEDGER_PREVIEW_LIMIT,
        UNREFERENCED_CONTEXT_CONTENT_CHAR_LIMIT,
    };
    use crate::ccproxy::utils::token_estimator::estimate_tokens;
    use crate::db::WorkflowAiContextMessage;
    use crate::db::{Agent, MainStore, WorkflowMessage};
    use crate::libs::tsid::TsidGenerator;
    use crate::tools::{TOOL_ASK_USER, TOOL_COMPLETE_WORKFLOW};
    use crate::workflow::react::constants::TASK_FINISHED;
    use crate::workflow::react::runtime_observation::{
        runtime_observation_metadata, RuntimeObservationType,
    };
    use crate::workflow::react::types::{
        ExecutionContext, StepType, TaskGoalSourcePreview, TaskGoalState, TaskGoalStatus,
    };
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn compression_summary_projection_marks_later_context_as_authoritative() {
        let projected = ContextManager::compression_summary_context_projection("checkpoint");
        assert!(projected.contains("CONTEXT_HANDOFF_PRECEDENCE"));
        assert!(projected.contains("The following raw-tail messages and fixed todo snapshot"));
        assert!(projected.ends_with("checkpoint"));
    }

    fn setup_store() -> (tempfile::TempDir, Arc<MainStore>) {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let db_path = dir.path().join("context_compression_test.db");
        let store = MainStore::new(&db_path).expect("failed to create MainStore");
        (dir, Arc::new(store))
    }

    fn insert_workflow(store: &Arc<MainStore>, session_id: &str) {
        let agent = Agent::new(
            "test-agent".to_string(),
            "Compression Test Agent".to_string(),
            None,
            Some("primary".to_string()),
            None,
            "You are a test agent.".to_string(),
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
            Some(4096),  // max_contexts
        );

        let store_guard = store.as_ref();
        store_guard
            .add_agent(&agent)
            .expect("failed to create agent");
        store_guard
            .create_workflow(session_id, "Initial query", "test-agent", None, None)
            .expect("failed to create workflow");
    }

    fn active_task_goal_state(source_message_ids: Vec<i64>, current_goal: &str) -> TaskGoalState {
        let latest_source_message_id = *source_message_ids
            .last()
            .expect("test task goal state requires a source");
        TaskGoalState {
            version: 1,
            status: TaskGoalStatus::Active,
            current_goal: Some(current_goal.to_string()),
            source_message_ids,
            latest_directive: Some(TaskGoalSourcePreview {
                source_message_id: latest_source_message_id,
                content: current_goal.to_string(),
            }),
            completion_evidence_message_id: None,
        }
    }

    #[test]
    fn current_token_estimate_includes_reasoning_content() {
        let message = WorkflowAiContextMessage {
            id: None,
            session_id: "session".to_string(),
            segment_id: 0,
            role: "assistant".to_string(),
            message: "Visible answer".to_string(),
            reasoning: Some("Hidden reasoning".to_string()),
            message_kind: "message".to_string(),
            message_subtype: None,
            metadata: None,
            source_message_id: None,
            created_at: None,
        };

        let expected = estimate_tokens("Visible answer") + estimate_tokens("Hidden reasoning");
        let actual = ContextManager::estimate_context_message_tokens(&message);

        assert_eq!(actual, expected);
    }

    #[test]
    fn current_token_estimate_includes_request_overhead() {
        let (_dir, store) = setup_store();
        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context = ContextManager::new(
            "overhead-estimate".to_string(),
            store,
            8_192,
            tsid_generator,
        );
        context.request_overhead_tokens = 1234.0;

        // An empty conversation must still report the overhead the next request will pay.
        assert_eq!(context.current_token_estimate(), 1234);
    }

    #[test]
    fn pressure_check_triggers_only_above_ninety_percent_of_input_budget() {
        let (_dir, store) = setup_store();
        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        for (max_tokens, output_reserve_tokens, threshold) in [
            (10_000, 0, 9_000),
            (10_000, 4_000, 5_400),
            (372_000, 32_000, 306_000),
            (372_000, 128_000, 219_600),
            (1_000_000, 128_000, 784_800),
            (10_000, 10_000, 0),
            (10_000, 12_000, 0),
        ] {
            let mut context = ContextManager::new(
                "pressure-threshold".to_string(),
                store.clone(),
                max_tokens,
                tsid_generator.clone(),
            );
            context.output_reserve_tokens = output_reserve_tokens;
            context.request_overhead_tokens = threshold as f64;
            assert!(
                !context.needs_pressure_compression(),
                "must not compress at or below 90%: window={max_tokens}, output={output_reserve_tokens}"
            );
            context.request_overhead_tokens += 1.0;
            assert!(
                context.needs_pressure_compression(),
                "must compress above 90%: window={max_tokens}, output={output_reserve_tokens}"
            );
        }
    }

    #[test]
    fn pressure_retained_tail_keeps_quarter_budget_independent_of_trigger() {
        let (_dir, store) = setup_store();
        let session_id = "pressure-retained-budget";
        insert_workflow(&store, session_id);
        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context =
            ContextManager::new(session_id.to_string(), store, 100_000, tsid_generator);
        context.output_reserve_tokens = 20_000;
        context.request_overhead_tokens = 1_000.0;

        assert_eq!(
            context.pressure_retained_raw_tail_budget(),
            20_000.0
                - context.request_overhead_tokens
                - context.pressure_todo_anchor_tokens()
                - context.pressure_handoff_reserve_tokens(),
            "retain 25% of the usable input budget before subtracting overhead and anchors"
        );
    }

    #[tokio::test]
    async fn pressure_check_subtracts_output_reservation_and_counts_overhead() {
        // 5600 overhead tokens exceed the reserved threshold ((10000 - 4000) * 0.90)
        // but fit the unreserved 9000-token threshold, isolating both accounting changes.
        async fn pressure_signal(output_reserve_tokens: usize) -> bool {
            let (_dir, store) = setup_store();
            let session_id = "pressure-accounting";
            insert_workflow(&store, session_id);
            let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
            let mut context =
                ContextManager::new(session_id.to_string(), store, 10_000, tsid_generator);
            context.output_reserve_tokens = output_reserve_tokens;
            context.request_overhead_tokens = 5600.0;
            let (_, needs_compression) = context
                .add_message(
                    "user".to_string(),
                    "hello".to_string(),
                    None,
                    None,
                    None,
                    0,
                    false,
                    None,
                    None,
                )
                .await
                .expect("failed to add message");
            needs_compression
        }

        assert!(
            !pressure_signal(0).await,
            "without an output reservation the overhead still fits the 90% window"
        );
        assert!(
            pressure_signal(4000).await,
            "the output reservation must lower the pressure threshold below the overhead"
        );
    }

    #[test]
    fn pressure_handoff_reserve_scales_with_large_context_windows() {
        let (_dir, store) = setup_store();
        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let context = ContextManager::new(
            "large-context-reserve".to_string(),
            store,
            372_000,
            tsid_generator,
        );

        assert_eq!(context.pressure_handoff_reserve_tokens(), 29_760.0);
    }

    #[test]
    fn legacy_unbounded_tool_projection_is_capped_without_mutating_file_results() {
        let mut tool_message = WorkflowMessage {
            id: Some(41),
            session_id: "session".to_string(),
            role: "tool".to_string(),
            message: "display result".to_string(),
            reasoning: None,
            message_kind: "message".to_string(),
            message_subtype: None,
            segment_id: 1,
            source_event_type: None,
            metadata: Some(json!({
                "tool_name": "bash",
                "execution_status": "completed",
                "llm_content": "x".repeat(UNREFERENCED_CONTEXT_CONTENT_CHAR_LIMIT + 2_000)
            })),
            attached_context: None,
            step_type: Some("observe".to_string()),
            step_index: 1,
            is_error: false,
            error_type: None,
            created_at: None,
        };

        let bounded = ContextManager::content_for_context_projection(&tool_message);
        assert!(bounded.contains("CONTEXT_PROJECTION_TRUNCATED"));
        assert!(
            bounded.chars().count() < UNREFERENCED_CONTEXT_CONTENT_CHAR_LIMIT + 2_000,
            "legacy llm_content must not be replayed unbounded"
        );

        tool_message.metadata = Some(json!({
            "tool_name": crate::tools::TOOL_EDIT_FILE,
            "execution_status": "completed",
            "llm_content": "x".repeat(UNREFERENCED_CONTEXT_CONTENT_CHAR_LIMIT + 2_000)
        }));
        let mutation_projection = ContextManager::content_for_context_projection(&tool_message);
        assert!(!mutation_projection.contains("CONTEXT_PROJECTION_TRUNCATED"));
        assert_eq!(
            mutation_projection.chars().count(),
            UNREFERENCED_CONTEXT_CONTENT_CHAR_LIMIT + 2_000,
            "file mutation results keep their tool-specific renderable projection"
        );
    }

    #[tokio::test]
    async fn manual_candidate_can_cover_a_terminal_completion() {
        let (_dir, store) = setup_store();
        let session_id = "manual-terminal-compression";
        insert_workflow(&store, session_id);
        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context = ContextManager::new(session_id.to_string(), store, 8_192, tsid_generator);

        context
            .add_message(
                "user".to_string(),
                "Finish the existing task".to_string(),
                None,
                None,
                None,
                0,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add user request");
        let completion = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                Some(StepType::Observe),
                1,
                false,
                None,
                Some(json!({
                    "tool_name": TOOL_COMPLETE_WORKFLOW,
                    "execution_status": "completed"
                })),
            )
            .await
            .expect("failed to add completion")
            .0;

        let (_, compressed_until_id) = context
            .build_manual_compression_candidate()
            .expect("manual terminal compression should include the completed task");
        assert_eq!(compressed_until_id, completion.id.expect("completion id"));
    }

    #[tokio::test]
    async fn compress_persists_summary_and_rebuilds_context_without_pruning_db_history() {
        let (_dir, store) = setup_store();
        let session_id = "session-compress-test";
        insert_workflow(&store, session_id);

        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context =
            ContextManager::new(session_id.to_string(), store.clone(), 4096, tsid_generator);

        let _ = context
            .add_message(
                "user".to_string(),
                "Initial query".to_string(),
                None,
                None,
                None,
                0,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add user message");

        for index in 0..16 {
            let _ = context
                .add_message(
                    if index % 2 == 0 {
                        "assistant".to_string()
                    } else {
                        "tool".to_string()
                    },
                    format!("message-{index} {}", "x".repeat(3000)),
                    None,
                    None,
                    None,
                    index + 1,
                    false,
                    None,
                    Some(json!({ "tool_call_id": format!("tool-{index}") })),
                )
                .await
                .expect("failed to add context message");
        }

        let completion_message = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_owned(),
                None,
                None,
                None,
                17,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add completion message")
            .0;
        let _ = context
            .add_message(
                "user".to_string(),
                "Follow-up task".to_string(),
                None,
                None,
                None,
                18,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add follow-up task");
        let _ = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                19,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add follow-up completion");
        let _ = context
            .add_message(
                "assistant".to_string(),
                "Starting next task".to_string(),
                None,
                None,
                None,
                20,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add active task marker");

        let (candidate_messages, compressed_until_id) = context
            .build_blocking_compression_candidate()
            .expect("complete_workflow should create a compressible segment");

        context
            .compress(
                "<state_snapshot>compressed</state_snapshot>".to_string(),
                99,
                compressed_until_id,
            )
            .await
            .expect("compression should persist");

        let snapshot = store
            .get_workflow_snapshot(session_id)
            .expect("failed to load snapshot");

        let summary_messages = snapshot
            .messages
            .iter()
            .filter(|m| m.message_kind == "summary")
            .count();

        assert_eq!(
            summary_messages, 1,
            "summary should be persisted exactly once"
        );
        assert!(
            snapshot.messages.len() >= 18,
            "compression should preserve the full database history"
        );
        assert!(
            snapshot
                .messages
                .iter()
                .any(|m| m.role == "user" && m.message == "Initial query"),
            "initial user query should remain in the stored history"
        );
        assert!(
            context.messages.iter().any(|m| m.message_kind == "summary"),
            "the in-memory context should include the persisted summary"
        );
        assert!(
            context.messages.len() < snapshot.messages.len(),
            "the runtime context should be compacted even when the database keeps full history"
        );
        assert_eq!(
            candidate_messages.last().and_then(|m| m.id),
            completion_message.id,
            "compression boundary should stop at the earliest compressible completion and keep the latest completed task in memory"
        );
        assert_eq!(Some(compressed_until_id), completion_message.id);
    }

    #[tokio::test]
    async fn compress_persists_hidden_todo_snapshot_in_stable_projection_order() {
        let (_dir, store) = setup_store();
        let session_id = "compression-todo-snapshot";
        insert_workflow(&store, session_id);
        store
            .update_workflow_todo_list(
                session_id,
                r#"[{"id":"todo-1","subject":"Persist first snapshot","status":"in_progress","description":"captured before compression"}]"#,
            )
            .expect("failed to seed todo list");

        let mut context = ContextManager::new(
            session_id.to_string(),
            store.clone(),
            4_096,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid")),
        );
        let boundary = context
            .add_message(
                "user".to_string(),
                "Original task".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add user message")
            .0;

        context
            .compress(
                "<state_snapshot>checkpoint</state_snapshot>".to_string(),
                2,
                boundary.id.expect("boundary id"),
            )
            .await
            .expect("compression should persist");

        let snapshot = store
            .get_workflow_snapshot(session_id)
            .expect("failed to load workflow snapshot");
        let todo_snapshot = snapshot
            .messages
            .iter()
            .find(|message| message.message_subtype.as_deref() == Some("compression_todo_snapshot"))
            .expect("non-empty todo list must create one hidden snapshot");
        let todo_snapshot_content = todo_snapshot.message.clone();

        assert_eq!(todo_snapshot.role, "user");
        assert_eq!(todo_snapshot.step_type.as_deref(), Some("observe"));
        assert_eq!(
            todo_snapshot
                .metadata
                .as_ref()
                .and_then(|meta| meta.get("message_kind")),
            Some(&json!("runtime_observation"))
        );
        assert_eq!(
            todo_snapshot
                .metadata
                .as_ref()
                .and_then(|meta| meta.get("observation_type")),
            Some(&json!("compression_todo_snapshot"))
        );
        assert_eq!(
            todo_snapshot
                .metadata
                .as_ref()
                .and_then(|meta| meta.get("llm_visibility")),
            Some(&json!("preserve_position"))
        );
        assert_eq!(
            todo_snapshot
                .metadata
                .as_ref()
                .and_then(|meta| meta.get("ui_visibility")),
            Some(&json!("hide"))
        );
        assert!(todo_snapshot_content.contains("<SYSTEM_REMINDER>"));
        assert!(todo_snapshot_content.contains("subject=Persist first snapshot"));
        assert!(todo_snapshot_content.contains("description=captured before compression"));

        let llm_messages = context.get_messages_for_llm();
        let summary_index = llm_messages
            .iter()
            .position(ContextManager::is_compression_summary_message)
            .expect("compression summary should be projected");
        let todo_index = llm_messages
            .iter()
            .position(|message| {
                message.message_subtype.as_deref() == Some("compression_todo_snapshot")
            })
            .expect("todo snapshot should be projected");
        assert!(summary_index < todo_index);
        assert_eq!(llm_messages[summary_index].role, "user");
        assert_eq!(llm_messages[todo_index].role, "user");

        store
            .update_workflow_todo_list(
                session_id,
                r#"[{"id":"todo-2","subject":"Changed after compression","status":"pending"}]"#,
            )
            .expect("failed to update todo list after compression");

        let mut restored = ContextManager::new(
            session_id.to_string(),
            store,
            4_096,
            Arc::new(TsidGenerator::new(2).expect("failed to create restore tsid")),
        );
        restored
            .load_history()
            .await
            .expect("restored projection should rebuild");
        let restored_snapshot = restored
            .get_messages_for_llm()
            .into_iter()
            .find(|message| message.message_subtype.as_deref() == Some("compression_todo_snapshot"))
            .expect("restored projection should retain the durable todo snapshot");
        assert_eq!(restored_snapshot.message, todo_snapshot_content);
        assert!(restored_snapshot.message.contains("Persist first snapshot"));
        assert!(!restored_snapshot
            .message
            .contains("Changed after compression"));
    }

    #[tokio::test]
    async fn compression_projects_compact_task_goal_before_summary_and_fixed_todo_snapshot() {
        let (_dir, store) = setup_store();
        let session_id = "compression-effective-objective";
        insert_workflow(&store, session_id);
        store
            .update_workflow_todo_list(
                session_id,
                r#"[{"id":"todo-1","subject":"Implement confirmed fixes","status":"in_progress"}]"#,
            )
            .expect("failed to seed todo list");

        let mut context = ContextManager::new(
            session_id.to_string(),
            store.clone(),
            4_096,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid")),
        );
        let initial = context
            .add_message(
                "user".to_string(),
                "Perform a read-only audit".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add initial directive")
            .0;
        let implementation = context
            .add_message(
                "user".to_string(),
                "Implement the confirmed fixes instead".to_string(),
                None,
                None,
                None,
                2,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add implementation directive")
            .0;
        let initial_id = initial.id.expect("initial directive id");
        let implementation_id = implementation.id.expect("implementation directive id");
        let ask_user_response = context
            .add_message(
                "user".to_string(),
                "Use the existing release branch".to_string(),
                None,
                None,
                None,
                3,
                false,
                None,
                Some(json!({
                    "ask_user_response": true,
                    "tool_call_id": "ask-user-1",
                })),
            )
            .await
            .expect("failed to add ask_user response")
            .0;
        let ask_user_response_id = ask_user_response.id.expect("ask_user response id");

        context
            .compress_with_task_goal_state(
                "<state_snapshot>checkpoint</state_snapshot>".to_string(),
                Some(active_task_goal_state(
                    vec![initial_id, implementation_id],
                    "Implement the confirmed fixes",
                )),
                4,
                ask_user_response_id,
            )
            .await
            .expect("compression should persist compact task goal");

        let snapshot = store
            .get_workflow_snapshot(session_id)
            .expect("failed to load workflow snapshot");
        let task_goal_message = snapshot
            .messages
            .iter()
            .find(|message| message.message_subtype.as_deref() == Some("current_task_goal"))
            .expect("compression must persist a compact task-goal observation");
        assert_eq!(task_goal_message.role, "user");
        assert_eq!(task_goal_message.step_type.as_deref(), Some("observe"));
        assert_eq!(
            task_goal_message
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("observation_type")),
            Some(&json!("current_task_goal"))
        );
        assert_eq!(
            task_goal_message
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("data"))
                .and_then(|data| data.get("task_goal_state"))
                .and_then(|state| state.get("source_message_ids")),
            Some(&json!([initial_id, implementation_id]))
        );
        assert_eq!(
            task_goal_message
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("data"))
                .and_then(|data| data.get("task_goal_state"))
                .and_then(|state| state.get("latest_directive"))
                .and_then(|directive| directive.get("source_message_id")),
            Some(&json!(implementation_id))
        );
        assert!(task_goal_message
            .message
            .contains("Implement the confirmed fixes"));
        assert!(!task_goal_message
            .message
            .contains("Use the existing release branch"));

        let llm_messages = context.get_messages_for_llm();
        let task_goal_index = llm_messages
            .iter()
            .position(|message| message.message_subtype.as_deref() == Some("current_task_goal"))
            .expect("compact task goal should be projected");
        let summary_index = llm_messages
            .iter()
            .position(ContextManager::is_compression_summary_message)
            .expect("summary should be projected");
        let todo_index = llm_messages
            .iter()
            .position(|message| {
                message.message_subtype.as_deref() == Some("compression_todo_snapshot")
            })
            .expect("todo snapshot should be projected");
        assert!(task_goal_index < summary_index && summary_index < todo_index);
        assert_eq!(llm_messages[task_goal_index].role, "user");
        assert_eq!(llm_messages[todo_index].role, "user");
    }

    #[tokio::test]
    async fn consecutive_compressions_project_only_latest_compact_task_goal_and_rebuild() {
        let (_dir, store) = setup_store();
        let session_id = "consecutive-compression-effective-objective";
        insert_workflow(&store, session_id);
        store
            .update_workflow_todo_list(
                session_id,
                r#"[{"id":"todo-1","subject":"Implement confirmed fixes","status":"in_progress"}]"#,
            )
            .expect("failed to seed first compression todo list");

        let mut context = ContextManager::new(
            session_id.to_string(),
            store.clone(),
            4_096,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid")),
        );
        let initial = context
            .add_message(
                "user".to_string(),
                "Perform a read-only audit".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add initial directive")
            .0;
        let implementation = context
            .add_message(
                "user".to_string(),
                "Implement the confirmed fixes instead".to_string(),
                None,
                None,
                None,
                2,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add implementation directive")
            .0;
        let initial_id = initial.id.expect("initial directive id");
        let implementation_id = implementation.id.expect("implementation directive id");

        context
            .compress_with_task_goal_state(
                "<state_snapshot>first checkpoint</state_snapshot>".to_string(),
                Some(active_task_goal_state(
                    vec![initial_id, implementation_id],
                    "Implement the confirmed fixes",
                )),
                3,
                implementation_id,
            )
            .await
            .expect("first compression should persist a compact task goal");

        // A later compression must not recreate a todo observation after the todo list is empty.
        store
            .update_workflow_todo_list(session_id, "[]")
            .expect("failed to clear todo list before second compression");
        let focused_implementation = context
            .add_message(
                "user".to_string(),
                "Continue the implementation and keep the scope focused".to_string(),
                None,
                None,
                None,
                4,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add later implementation directive")
            .0;
        let focused_implementation_id = focused_implementation.id.expect("later directive id");

        context
            .compress_with_task_goal_state(
                "<state_snapshot>second checkpoint</state_snapshot>".to_string(),
                Some(active_task_goal_state(
                    vec![initial_id, implementation_id, focused_implementation_id],
                    "Continue the focused implementation",
                )),
                5,
                focused_implementation_id,
            )
            .await
            .expect("second compression should persist the latest compact task goal");

        let assert_latest_projection = |messages: Vec<WorkflowMessage>| {
            let task_goal_messages = messages
                .iter()
                .filter(|message| message.message_subtype.as_deref() == Some("current_task_goal"))
                .collect::<Vec<_>>();
            assert_eq!(
                task_goal_messages.len(),
                1,
                "the AI projection must retain only the latest compact task-goal observation"
            );
            assert!(task_goal_messages[0]
                .message
                .contains("Continue the focused implementation"));
            assert!(!task_goal_messages[0]
                .message
                .contains("Perform a read-only audit"));
            assert_eq!(
                task_goal_messages[0]
                    .metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("data"))
                    .and_then(|data| data.get("task_goal_state"))
                    .and_then(|state| state.get("source_message_ids")),
                Some(&json!([
                    initial_id,
                    implementation_id,
                    focused_implementation_id
                ]))
            );
            let task_goal_index = messages
                .iter()
                .position(|message| message.message_subtype.as_deref() == Some("current_task_goal"))
                .expect("latest compact task goal should be projected");
            let summary_index = messages
                .iter()
                .position(ContextManager::is_compression_summary_message)
                .expect("latest summary should be projected");
            assert!(task_goal_index < summary_index);
            assert!(messages[summary_index]
                .message
                .contains("second checkpoint"));
            assert!(messages.iter().all(|message| {
                message.message_subtype.as_deref() != Some("compression_todo_snapshot")
            }));
            assert!(messages.iter().all(|message| {
                message.message_subtype.as_deref() != Some("effective_task_objective")
            }));
        };

        assert_latest_projection(context.get_messages_for_llm());

        let mut restored = ContextManager::new(
            session_id.to_string(),
            store,
            4_096,
            Arc::new(TsidGenerator::new(2).expect("failed to create restore tsid")),
        );
        restored
            .load_history()
            .await
            .expect("restored projection should rebuild from durable history");
        assert_latest_projection(restored.get_messages_for_llm());
    }

    #[tokio::test]
    async fn compact_task_goal_excludes_newer_raw_tail_user_messages() {
        let (_dir, store) = setup_store();
        let session_id = "compression-user-context-tail";
        insert_workflow(&store, session_id);

        let mut context = ContextManager::new(
            session_id.to_string(),
            store,
            4_096,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid")),
        );
        let boundary = context
            .add_message(
                "user".to_string(),
                "Initial implementation directive".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add boundary directive")
            .0;

        let boundary_id = boundary.id.expect("boundary id");
        context
            .compress_with_task_goal_state(
                "<state_snapshot>checkpoint</state_snapshot>".to_string(),
                Some(active_task_goal_state(
                    vec![boundary_id],
                    "Initial implementation directive",
                )),
                2,
                boundary_id,
            )
            .await
            .expect("compression should persist a boundary snapshot");

        let _ = context
            .add_message(
                "user".to_string(),
                "Later raw-tail implementation correction".to_string(),
                None,
                None,
                None,
                3,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add later user correction");

        let messages = context.get_messages_for_llm();
        let task_goal_index = messages
            .iter()
            .position(|message| message.message_subtype.as_deref() == Some("current_task_goal"))
            .expect("compact task goal should be projected");
        let summary_index = messages
            .iter()
            .position(ContextManager::is_compression_summary_message)
            .expect("summary should be projected");
        let raw_tail_indices = messages
            .iter()
            .enumerate()
            .filter_map(|(index, message)| {
                message
                    .message
                    .contains("Later raw-tail implementation correction")
                    .then_some(index)
            })
            .collect::<Vec<_>>();

        assert!(messages[task_goal_index]
            .message
            .contains("Initial implementation directive"));
        assert!(!messages[task_goal_index]
            .message
            .contains("Later raw-tail implementation correction"));
        assert_eq!(
            raw_tail_indices.len(),
            1,
            "the newer user message must not be duplicated"
        );
        assert!(task_goal_index < summary_index && summary_index < raw_tail_indices[0]);
    }

    #[tokio::test]
    async fn compact_task_goal_preserves_sources_across_completed_segments() {
        let (_dir, store) = setup_store();
        let session_id = "compression-user-context-related-segments";
        insert_workflow(&store, session_id);

        let mut context = ContextManager::new(
            session_id.to_string(),
            store,
            4_096,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid")),
        );
        let initial = context
            .add_message(
                "user".to_string(),
                "Perform a read-only audit first".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add initial directive")
            .0;
        let _ = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                2,
                false,
                None,
                Some(json!({
                    "tool_name": TOOL_COMPLETE_WORKFLOW,
                    "execution_status": "completed",
                })),
            )
            .await
            .expect("failed to add completed segment marker");
        let implementation = context
            .add_message(
                "user".to_string(),
                "Implement the confirmed fixes instead.\n<SYSTEM_REMINDER>This is a new context segment following earlier completed work.</SYSTEM_REMINDER>".to_string(),
                None,
                None,
                None,
                3,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add implementation directive")
            .0;
        let initial_id = initial.id.expect("initial directive id");
        let implementation_id = implementation.id.expect("implementation directive id");

        context
            .compress_with_task_goal_state(
                "<state_snapshot>checkpoint</state_snapshot>".to_string(),
                Some(active_task_goal_state(
                    vec![initial_id, implementation_id],
                    "Implement the confirmed fixes",
                )),
                4,
                implementation_id,
            )
            .await
            .expect("compression should preserve related task-goal sources");

        let task_goal = context
            .get_messages_for_llm()
            .into_iter()
            .find(|message| message.message_subtype.as_deref() == Some("current_task_goal"))
            .expect("compact task goal should be projected");
        assert_eq!(
            task_goal
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("data"))
                .and_then(|data| data.get("task_goal_state"))
                .and_then(|state| state.get("source_message_ids")),
            Some(&json!([initial_id, implementation_id]))
        );
        assert!(task_goal.message.contains("Implement the confirmed fixes"));
        assert!(!task_goal
            .message
            .contains("This is a new context segment following earlier completed work"));
    }

    #[tokio::test]
    async fn task_goal_ledger_remains_active_after_completed_segment_when_user_continues() {
        let (_dir, store) = setup_store();
        let session_id = "task-goal-ledger-across-completion";
        insert_workflow(&store, session_id);
        let mut context = ContextManager::new(
            session_id.to_string(),
            store,
            4_096,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid")),
        );
        let audit = context
            .add_message(
                "user".to_string(),
                "Audit the workflow display first".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add audit directive")
            .0;
        let _completion = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                2,
                false,
                None,
                Some(json!({
                    "tool_name": TOOL_COMPLETE_WORKFLOW,
                    "execution_status": "completed",
                })),
            )
            .await
            .expect("failed to add completion marker");
        let implementation = context
            .add_message(
                "user".to_string(),
                "Implement the confirmed fixes.\n<SYSTEM_REMINDER>runtime-only note</SYSTEM_REMINDER>"
                    .to_string(),
                None,
                None,
                None,
                3,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add implementation directive")
            .0;
        let audit_id = audit.id.expect("audit directive id");
        let implementation_id = implementation.id.expect("implementation directive id");

        let ledger = context
            .task_goal_ledger_for_compression(implementation_id)
            .expect("task-goal ledger should derive from durable messages");
        assert_eq!(ledger.source_message_ids, vec![audit_id, implementation_id]);
        assert!(ledger.requires_active_goal);
        assert_eq!(ledger.completion_evidence_message_id, None);
        assert!(ledger
            .source_previews
            .iter()
            .any(|preview| preview.content.contains("Implement the confirmed fixes")));
        assert!(ledger
            .source_previews
            .iter()
            .all(|preview| !preview.content.contains("runtime-only note")));
    }

    #[tokio::test]
    async fn task_goal_ledger_bounds_long_user_history_without_dropping_source_ids() {
        let (_dir, store) = setup_store();
        let session_id = "task-goal-ledger-bounded-history";
        insert_workflow(&store, session_id);
        let mut context = ContextManager::new(
            session_id.to_string(),
            store,
            4_096,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid")),
        );
        let mut source_ids = Vec::new();
        for index in 0..10 {
            let message = context
                .add_message(
                    "user".to_string(),
                    format!("directive-{index}: {}", "x".repeat(2_000)),
                    None,
                    None,
                    None,
                    index,
                    false,
                    None,
                    None,
                )
                .await
                .expect("failed to add directive")
                .0;
            source_ids.push(message.id.expect("directive id"));
        }
        let ledger = context
            .task_goal_ledger_for_compression(*source_ids.last().expect("latest source id"))
            .expect("task-goal ledger should derive from durable messages");
        assert_eq!(ledger.source_message_ids, source_ids);
        assert_eq!(ledger.source_previews.len(), TASK_GOAL_LEDGER_PREVIEW_LIMIT);
        assert!(ledger
            .source_previews
            .iter()
            .all(|preview| preview.content.chars().count() <= TASK_GOAL_LEDGER_PREVIEW_CHAR_LIMIT));
    }

    #[tokio::test]
    async fn manual_clear_resets_task_goal_ledger_sources() {
        let (_dir, store) = setup_store();
        let session_id = "task-goal-ledger-manual-clear";
        insert_workflow(&store, session_id);
        let mut context = ContextManager::new(
            session_id.to_string(),
            store,
            4_096,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid")),
        );
        let old = context
            .add_message(
                "user".to_string(),
                "Old task must not survive a manual clear".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add old directive")
            .0;
        let old_id = old.id.expect("old directive id");
        context
            .begin_manual_clear_context_segment(2)
            .await
            .expect("manual clear should persist its durable marker");
        let current = context
            .add_message(
                "user".to_string(),
                "Current task after manual clear".to_string(),
                None,
                None,
                None,
                3,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add current directive")
            .0;
        let current_id = current.id.expect("current directive id");

        let ledger = context
            .task_goal_ledger_for_compression(current_id)
            .expect("task-goal ledger should respect manual clear");
        assert_eq!(ledger.source_message_ids, vec![current_id]);
        assert!(!ledger.source_message_ids.contains(&old_id));
        assert!(ledger.requires_active_goal);
    }

    #[tokio::test]
    async fn compact_task_goal_keeps_large_user_source_out_of_llm_projection() {
        let (_dir, store) = setup_store();
        let session_id = "compression-user-context-reference";
        insert_workflow(&store, session_id);

        let mut context = ContextManager::new(
            session_id.to_string(),
            store,
            4_096,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid")),
        );
        let large_user_message = format!(
            "Preserve the implementation mode.\n{}\nOMITTED-MIDDLE-SENTINEL\n{}\nKeep the final verification focused.",
            "a".repeat(9_000),
            "b".repeat(9_000),
        );
        let persisted = context
            .add_message(
                "user".to_string(),
                large_user_message.clone(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add large user directive")
            .0;
        let message_id = persisted.id.expect("large directive id");
        let reference = crate::workflow::react::user_context::reference_large_user_context(
            message_id,
            &large_user_message,
            None,
        )
        .expect("large input should use a durable reference");
        context
            .update_message_metadata(
                message_id,
                crate::workflow::react::user_context::merge_reference_metadata(None, &reference),
            )
            .await
            .expect("failed to attach user context reference");

        context
            .compress_with_task_goal_state(
                "<state_snapshot>checkpoint</state_snapshot>".to_string(),
                Some(active_task_goal_state(
                    vec![message_id],
                    "Preserve implementation mode and keep final verification focused",
                )),
                2,
                message_id,
            )
            .await
            .expect("compression should persist a compact task goal");

        let task_goal = context
            .get_messages_for_llm()
            .into_iter()
            .find(|message| message.message_subtype.as_deref() == Some("current_task_goal"))
            .expect("compact task goal should be projected");
        assert!(task_goal
            .message
            .contains("Preserve implementation mode and keep final verification focused"));
        assert!(!task_goal.message.contains("USER_CONTEXT_REFERENCE"));
        assert!(!task_goal.message.contains("OMITTED-MIDDLE-SENTINEL"));
        assert!(task_goal.message.len() < 2_000);
    }

    #[tokio::test]
    async fn compress_skips_hidden_todo_snapshot_when_todo_list_is_empty() {
        let (_dir, store) = setup_store();
        let session_id = "compression-empty-todo-snapshot";
        insert_workflow(&store, session_id);

        let mut context = ContextManager::new(
            session_id.to_string(),
            store.clone(),
            4_096,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid")),
        );
        let boundary = context
            .add_message(
                "user".to_string(),
                "Original task".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add user message")
            .0;

        context
            .compress(
                "<state_snapshot>checkpoint</state_snapshot>".to_string(),
                2,
                boundary.id.expect("boundary id"),
            )
            .await
            .expect("compression should persist");

        let snapshot = store
            .get_workflow_snapshot(session_id)
            .expect("failed to load workflow snapshot");
        assert!(snapshot.messages.iter().all(|message| {
            message.message_subtype.as_deref() != Some("compression_todo_snapshot")
        }));
        assert!(context.get_messages_for_llm().iter().all(|message| {
            message.message_subtype.as_deref() != Some("compression_todo_snapshot")
        }));
    }

    #[tokio::test]
    async fn load_history_without_summary_keeps_full_history() {
        let (_dir, store) = setup_store();
        let session_id = "session-no-summary-test";
        insert_workflow(&store, session_id);

        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context =
            ContextManager::new(session_id.to_string(), store.clone(), 4096, tsid_generator);

        let _ = context
            .add_message(
                "user".to_string(),
                "Initial query".to_string(),
                None,
                None,
                None,
                0,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add initial user message");

        let _ = context
            .add_message(
                "assistant".to_string(),
                "Assistant reply".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add assistant message");

        let _ = context
            .add_message(
                "user".to_string(),
                "Second user question".to_string(),
                None,
                None,
                None,
                2,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add second user message");

        let mut restored = ContextManager::new(
            session_id.to_string(),
            store.clone(),
            4096,
            Arc::new(TsidGenerator::new(2).expect("failed to create tsid")),
        );
        restored
            .load_history()
            .await
            .expect("load history should succeed");

        let snapshot = store
            .get_workflow_snapshot(session_id)
            .expect("failed to load snapshot");

        assert_eq!(
            restored.messages.len(),
            snapshot.messages.len(),
            "history without summary should remain uncompressed"
        );
    }

    #[tokio::test]
    async fn load_history_recovers_segment_id_from_snapshot_and_rebuilds_ai_cache() {
        let (_dir, store) = setup_store();
        let session_id = "session-segment-recovery-test";
        insert_workflow(&store, session_id);

        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context =
            ContextManager::new(session_id.to_string(), store.clone(), 4096, tsid_generator);

        let _ = context
            .add_message(
                "user".to_string(),
                "Initial query".to_string(),
                None,
                None,
                None,
                0,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add initial user message");

        let _ = context
            .add_message(
                "assistant".to_string(),
                "Assistant reply".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add assistant message");

        {
            let store_guard = store.as_ref();
            let mut execution_context = ExecutionContext::new(session_id.to_string());
            execution_context.state = crate::workflow::react::types::RuntimeState::Running;
            execution_context.current_segment_id = 3;
            store_guard
                .upsert_execution_context(&execution_context)
                .expect("failed to persist execution context");
        }

        store
            .db_runtime()
            .expect("failed to obtain database runtime")
            .write_blocking(move |conn| {
                conn.execute(
                    "DELETE FROM workflow_context_messages WHERE session_id = ?1",
                    rusqlite::params![session_id],
                )?;
                Ok(())
            })
            .expect("failed to clear ai cache");

        let mut restored = ContextManager::new(
            session_id.to_string(),
            store.clone(),
            4096,
            Arc::new(TsidGenerator::new(2).expect("failed to create tsid")),
        );
        restored
            .load_history()
            .await
            .expect("load history should succeed");

        assert_eq!(restored.current_segment_id, 3);
        assert!(
            restored
                .ai_context_messages
                .iter()
                .all(|message| message.segment_id == 3),
            "rebuilt AI cache should adopt the recovered current segment id"
        );

        let persisted_segment_id = store
            .db_runtime()
            .expect("failed to obtain database runtime")
            .read_blocking(move |conn| {
                Ok(conn.query_row(
                    "SELECT MAX(segment_id) FROM workflow_context_messages WHERE session_id = ?1",
                    rusqlite::params![session_id],
                    |row| row.get::<_, i32>(0),
                )?)
            })
            .expect("failed to read persisted ai cache segment id");
        assert_eq!(persisted_segment_id, 3);
    }

    #[tokio::test]
    async fn build_rollup_compression_candidate_starts_after_previous_summary() {
        let (_dir, store) = setup_store();
        let session_id = "session-summary-boundary-test";
        insert_workflow(&store, session_id);

        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context =
            ContextManager::new(session_id.to_string(), store.clone(), 4096, tsid_generator);

        let _ = context
            .add_message(
                "user".to_string(),
                "task 1".to_string(),
                None,
                None,
                None,
                0,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add first task");
        let completion_message_1 = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add first completion message")
            .0;

        context
            .compress(
                "<state_snapshot>task1</state_snapshot>".to_string(),
                2,
                completion_message_1
                    .id
                    .expect("complete_workflow should have id"),
            )
            .await
            .expect("initial compression should succeed");

        let _ = context
            .add_message(
                "user".to_string(),
                "task 2".to_string(),
                None,
                None,
                None,
                3,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add second task");
        let _completion_message_2 = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                4,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add second completion message")
            .0;
        let _ = context
            .add_message(
                "user".to_string(),
                "task 3".to_string(),
                None,
                None,
                None,
                5,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add third task");
        let completion_message_3 = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                6,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add third completion message")
            .0;
        let _ = context
            .add_message(
                "user".to_string(),
                "task 4".to_string(),
                None,
                None,
                None,
                7,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add fourth task");
        let completion_message_4 = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                8,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add fourth completion message")
            .0;
        let post_finish = context
            .add_message(
                "user".to_string(),
                "task 5".to_string(),
                None,
                None,
                None,
                9,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add active task")
            .0;

        let (candidate, compressed_until_id) = context
            .build_rollup_compression_candidate()
            .expect("third uncompressed completed task should trigger rollup");

        assert_eq!(
            candidate.first().map(|m| m.message_kind.as_str()),
            Some("summary"),
            "incremental compression should start from the latest summary"
        );
        assert_eq!(
            candidate.last().and_then(|m| m.id),
            completion_message_3.id,
            "incremental compression should stop at the second completion after the latest summary so the latest completed task remains available"
        );
        assert_eq!(
            compressed_until_id,
            completion_message_3
                .id
                .expect("completion message id missing")
        );
        assert!(
            context
                .messages
                .iter()
                .any(|m| m.id == completion_message_4.id),
            "the latest completed task should remain available in memory"
        );
        assert!(
            context.messages.iter().any(|m| m.id == post_finish.id),
            "messages after the compression boundary should stay in memory"
        );
    }

    #[tokio::test]
    async fn build_rollup_compression_candidate_requires_three_finished_tasks_for_initial_summary()
    {
        let (_dir, store) = setup_store();
        let session_id = "session-initial-rollup-test";
        insert_workflow(&store, session_id);

        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context =
            ContextManager::new(session_id.to_string(), store.clone(), 4096, tsid_generator);

        let _ = context
            .add_message(
                "user".to_string(),
                "task 1".to_string(),
                None,
                None,
                None,
                0,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add first task");
        let _ = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add first finish task");

        let _ = context
            .add_message(
                "user".to_string(),
                "task 2".to_string(),
                None,
                None,
                None,
                2,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add second task");
        let completion_message_2 = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                3,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add second completion message")
            .0;

        assert!(
            context.build_rollup_compression_candidate().is_none(),
            "initial rollup should wait until three finished segments exist"
        );

        let _ = context
            .add_message(
                "user".to_string(),
                "task 3".to_string(),
                None,
                None,
                None,
                4,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add third task");
        let _completion_message_3 = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                5,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add third completion message")
            .0;

        assert!(
            context.build_rollup_compression_candidate().is_none(),
            "initial rollup should wait until a new active task starts after the retained completed task"
        );

        let _active_message = context
            .add_message(
                "assistant".to_string(),
                "Starting task 4".to_string(),
                None,
                None,
                None,
                6,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add active task marker");

        let (candidate, compressed_until_id) = context.build_rollup_compression_candidate().expect(
            "initial rollup should trigger after three finished segments once active work resumes",
        );

        assert!(
            candidate
                .first()
                .is_some_and(|m| !ContextManager::is_summary_message(m)),
            "initial rollup should start from raw history when no summary exists"
        );
        assert_eq!(
            candidate.last().and_then(|m| m.id),
            completion_message_2.id,
            "initial rollup should stop at the second successful completion"
        );
        assert_eq!(
            compressed_until_id,
            completion_message_2
                .id
                .expect("completion message id missing")
        );
    }

    #[tokio::test]
    async fn rollup_candidate_requires_three_finished_segments_after_summary() {
        let (_dir, store) = setup_store();
        let session_id = "session-rollup-threshold-test";
        insert_workflow(&store, session_id);

        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context =
            ContextManager::new(session_id.to_string(), store.clone(), 4096, tsid_generator);

        let _ = context
            .add_message(
                "user".to_string(),
                "task 1".to_string(),
                None,
                None,
                None,
                0,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add first task");
        let completion_message_1 = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add first completion message")
            .0;

        context
            .compress(
                "<state_snapshot>task1</state_snapshot>".to_string(),
                2,
                completion_message_1
                    .id
                    .expect("completion message should have id"),
            )
            .await
            .expect("initial compression should succeed");

        let _ = context
            .add_message(
                "user".to_string(),
                "task 2".to_string(),
                None,
                None,
                None,
                3,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add second task");
        let _completion_message_2 = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                4,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add second finish task")
            .0;

        assert!(
            context.build_rollup_compression_candidate().is_none(),
            "background rollup should not trigger until three finished segments exist after the latest summary"
        );

        let _ = context
            .add_message(
                "user".to_string(),
                "task 3".to_string(),
                None,
                None,
                None,
                5,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add third task");
        let _completion_message_3 = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                6,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add third completion message")
            .0;

        assert!(
            context.build_rollup_compression_candidate().is_none(),
            "background rollup should wait until a new active task starts after the retained completed task"
        );

        let _ = context
            .add_message(
                "assistant".to_string(),
                "Starting task 4".to_string(),
                None,
                None,
                None,
                7,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add active task marker");
        let _ = context
            .add_message(
                "user".to_string(),
                "task 4".to_string(),
                None,
                None,
                None,
                7,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add fourth task");
        let _completion_message_4 = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                8,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add fourth completion message")
            .0;
        let _ = context
            .add_message(
                "assistant".to_string(),
                "Starting task 5".to_string(),
                None,
                None,
                None,
                9,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add active task after fourth completion");

        let (_, compressed_until_id) = context
            .build_rollup_compression_candidate()
            .expect("background rollup should trigger after three finished segments exist after the latest summary");
        assert_eq!(
            compressed_until_id,
            _completion_message_3
                .id
                .expect("third completion message id missing")
        );
    }

    #[tokio::test]
    async fn blocking_candidate_keeps_latest_completed_task_once_work_resumes() {
        let (_dir, store) = setup_store();
        let session_id = "session-blocking-threshold-test";
        insert_workflow(&store, session_id);

        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context =
            ContextManager::new(session_id.to_string(), store.clone(), 4096, tsid_generator);

        let _ = context
            .add_message(
                "user".to_string(),
                "task 1".to_string(),
                None,
                None,
                None,
                0,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add first task");
        let completion_message_1 = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add first completion message")
            .0;

        assert!(
            context.build_blocking_compression_candidate().is_none(),
            "blocking compression should not remove the only completed task"
        );

        let _ = context
            .add_message(
                "user".to_string(),
                "task 2".to_string(),
                None,
                None,
                None,
                2,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add second task");
        let _completion_message_2 = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                3,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add second completion message")
            .0;

        assert!(
            context.build_blocking_compression_candidate().is_none(),
            "blocking compression should wait for a new active task after the retained completion"
        );

        let _ = context
            .add_message(
                "assistant".to_string(),
                "Starting task 3".to_string(),
                None,
                None,
                None,
                4,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add active task marker");

        let (_, compressed_until_id) = context
            .build_blocking_compression_candidate()
            .expect("blocking compression should keep the latest completed task");
        assert_eq!(
            compressed_until_id,
            completion_message_1
                .id
                .expect("completion message id missing")
        );
        context
            .compress(
                json!({
                    "schema_version": 2,
                    "kind": "pressure_handoff",
                    "as_of_boundary": {"compressed_until_message_id": compressed_until_id},
                    "confirmed_facts": [], "facts_to_verify": [], "completed_work": [],
                    "open_threads_at_boundary": [], "file_changes": [], "technical_invariants": [],
                    "warnings_and_do_not_repeat": [], "environment_constraints": [],
                    "credential_references": [], "review_rounds": []
                })
                .to_string(),
                5,
                compressed_until_id,
            )
            .await
            .expect("pressure checkpoint should compact completed tasks");
        assert!(
            context
                .get_messages_for_llm()
                .iter()
                .any(|message| message.role == "user" && message.message.contains("task 1")),
            "the original main user question must remain a permanent projection anchor"
        );
    }

    #[tokio::test]
    async fn completed_task_pressure_candidate_bounds_large_multi_task_tail() {
        let (_dir, store) = setup_store();
        let session_id = "session-completed-pressure-budget-test";
        insert_workflow(&store, session_id);
        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context = ContextManager::new(session_id.to_string(), store, 8_192, tsid_generator);

        let mut completion_ids = Vec::new();
        for task in 1..=3 {
            context
                .add_message(
                    "user".to_string(),
                    format!("task {task}"),
                    None,
                    None,
                    None,
                    task * 2,
                    false,
                    None,
                    None,
                )
                .await
                .expect("failed to add task");
            if task == 2 {
                context
                    .add_message(
                        "assistant".to_string(),
                        "large completed-task history ".repeat(1_000),
                        None,
                        None,
                        Some(StepType::Think),
                        task * 2,
                        false,
                        None,
                        None,
                    )
                    .await
                    .expect("failed to add large history");
            }
            let completion = context
                .add_message(
                    "tool".to_string(),
                    TASK_FINISHED.to_string(),
                    None,
                    None,
                    Some(StepType::Observe),
                    task * 2 + 1,
                    false,
                    None,
                    Some(json!({
                        "tool_name": TOOL_COMPLETE_WORKFLOW,
                        "execution_status": "completed"
                    })),
                )
                .await
                .expect("failed to add completion")
                .0;
            completion_ids.push(completion.id.expect("completion id"));
        }
        context
            .add_message(
                "assistant".to_string(),
                "starting the next task".to_string(),
                None,
                None,
                Some(StepType::Think),
                8,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add active task marker");

        let (_, compressed_until_id) = context
            .build_blocking_compression_candidate()
            .expect("pressure candidate should bound the large completed-task tail");
        assert_eq!(
            compressed_until_id, completion_ids[1],
            "budgeting should compress through the second completed task rather than retain its large history"
        );
        let retained_tokens = context
            .messages
            .iter()
            .skip_while(|message| message.id != Some(compressed_until_id))
            .skip(1)
            .map(ContextManager::estimate_workflow_message_tokens)
            .sum::<f64>();
        assert!(
            retained_tokens <= context.pressure_retained_raw_tail_budget(),
            "retained raw tail must fit the total pressure budget"
        );
    }

    #[tokio::test]
    async fn pressure_candidate_compresses_active_task_at_safe_tool_boundary() {
        let (_dir, store) = setup_store();
        let session_id = "session-active-pressure-test";
        insert_workflow(&store, session_id);

        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context =
            ContextManager::new(session_id.to_string(), store.clone(), 8192, tsid_generator);
        store
            .update_workflow_todo_list(
                session_id,
                &serde_json::to_string(&vec![
                    json!({
                        "id": "todo-1",
                        "subject": "Keep current execution context bounded",
                        "status": "in_progress",
                        "description": "budget detail ".repeat(60)
                    }),
                    json!({
                        "id": "todo-2",
                        "subject": "Verify handoff",
                        "status": "pending"
                    }),
                ])
                .expect("todo json"),
            )
            .expect("store authoritative todo");

        let _ = context
            .add_message(
                "user".to_string(),
                "Investigate the active task".to_string(),
                None,
                None,
                None,
                0,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add task");
        let historical_message = context
            .add_message(
                "assistant".to_string(),
                "Historical tool analysis ".repeat(1000),
                None,
                None,
                Some(StepType::Think),
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add compressible history")
            .0;
        let _ = context
            .add_message(
                "assistant".to_string(),
                "Calling a tool".to_string(),
                None,
                None,
                Some(StepType::Think),
                1,
                false,
                None,
                Some(json!({ "tool_calls": [
                    { "id": "tool-1", "function": { "name": "read_file" } },
                    { "id": "tool-2", "function": { "name": "read_file" } },
                    { "id": "tool-3", "function": { "name": "read_file" } },
                    { "id": "tool-4", "function": { "name": "read_file" } },
                    { "id": "tool-5", "function": { "name": "grep" } }
                ] })),
            )
            .await
            .expect("failed to add tool call");
        let _first_tool_result = context
            .add_message(
                "tool".to_string(),
                "tool result".to_string(),
                None,
                None,
                Some(StepType::Observe),
                1,
                false,
                None,
                Some(json!({ "tool_call_id": "tool-1", "tool_name": "read_file", "execution_status": "completed" })),
            )
            .await
            .expect("failed to add tool result")
            .0;
        for tool_call_id in ["tool-2", "tool-3", "tool-4"] {
            context
                .add_message(
                    "tool".to_string(),
                    format!("result for {tool_call_id}"),
                    None,
                    None,
                    Some(StepType::Observe),
                    1,
                    false,
                    None,
                    Some(json!({
                        "tool_call_id": tool_call_id,
                        "tool_name": "read_file",
                        "execution_status": "completed"
                    })),
                )
                .await
                .expect("failed to add batched tool result");
        }
        let _tool_result = context
            .add_message(
                "tool".to_string(),
                "final tool result".to_string(),
                None,
                None,
                Some(StepType::Observe),
                1,
                false,
                None,
                Some(json!({
                    "tool_call_id": "tool-5",
                    "tool_name": "grep",
                    "execution_status": "completed",
                    "llm_content": "provider-visible final tool result"
                })),
            )
            .await
            .expect("failed to add final batched tool result")
            .0;
        let _ = context
            .add_message(
                "assistant".to_string(),
                "Recent active context ".repeat(100),
                None,
                None,
                Some(StepType::Think),
                2,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add active context");

        let (candidate, compressed_until_id) = context
            .build_pressure_compression_candidate()
            .expect("pressure compression should summarize earlier active-task context");
        assert_eq!(
            compressed_until_id,
            historical_message
                .id
                .expect("historical message id missing"),
            "the dynamic todo anchor cost should advance compression to an earlier safe boundary"
        );
        assert!(
            candidate.iter().any(|message| message.role == "user"),
            "the permanent user anchor must stay available to compression"
        );
        let todo_tokens = estimate_tokens(&ContextManager::render_authoritative_todo_list(
            &store
                .get_todo_list_for_workflow(session_id)
                .expect("authoritative todo"),
        ));
        let boundary_idx = context
            .messages
            .iter()
            .position(|message| message.id == Some(compressed_until_id))
            .expect("compression boundary message");
        let raw_tail_tokens = context.messages[boundary_idx + 1..]
            .iter()
            .map(ContextManager::estimate_workflow_message_tokens)
            .sum::<f64>();
        let permanent_anchor_tokens = context.messages[..boundary_idx]
            .iter()
            .filter(|message| message.role == "user")
            .map(ContextManager::estimate_workflow_message_tokens)
            .sum::<f64>();
        let pressure_target = context.max_tokens as f64 * 0.25;
        assert!(
            permanent_anchor_tokens
                + todo_tokens
                + context.pressure_handoff_reserve_tokens()
                + raw_tail_tokens
                <= pressure_target,
            "fixed anchors, dynamic todo, expected handoff, and selected safe tail must fit the pressure target"
        );
        let before = context.current_token_estimate();
        context
            .compress(
                serde_json::json!({
                    "schema_version": 2,
                    "kind": "pressure_handoff",
                    "as_of_boundary": {"compressed_until_message_id": compressed_until_id},
                    "confirmed_facts": [], "facts_to_verify": [], "completed_work": [],
                    "open_threads_at_boundary": [], "file_changes": [], "technical_invariants": [],
                    "warnings_and_do_not_repeat": [], "environment_constraints": [],
                    "credential_references": [], "review_rounds": []
                })
                .to_string(),
                3,
                compressed_until_id,
            )
            .await
            .expect("v2 pressure checkpoint should rebuild the projection");
        let after = context.current_token_estimate();
        assert!(
            after < before / 2,
            "controlled large history must shrink materially: before={before}, after={after}"
        );
        assert!(
            context
                .get_messages_for_llm()
                .iter()
                .any(|message| message.role == "user"),
            "the permanent user anchor must remain projected after compaction"
        );
    }

    #[tokio::test]
    async fn compression_keeps_waiting_ask_user_in_raw_tail() {
        let (_dir, store) = setup_store();
        let session_id = "compression-waiting-ask-user";
        insert_workflow(&store, session_id);

        let mut context = ContextManager::new(
            session_id.to_string(),
            store.clone(),
            8_192,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid generator")),
        );
        context
            .add_message(
                "user".to_string(),
                "Choose an implementation path".to_string(),
                None,
                None,
                None,
                0,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add user message");
        let (safe_boundary, _) = context
            .add_message(
                "assistant".to_string(),
                "Completed prior analysis.".to_string(),
                None,
                None,
                Some(StepType::Think),
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add safe boundary");
        context
            .add_message(
                "assistant".to_string(),
                "Need a decision.".to_string(),
                None,
                None,
                Some(StepType::Think),
                2,
                false,
                None,
                Some(json!({
                    "tool_calls": [{
                        "id": "ask-user-1",
                        "function": { "name": TOOL_ASK_USER }
                    }]
                })),
            )
            .await
            .expect("failed to add ask_user call");
        let choices = r#"[{"title":"Select a path","options":["A","B"]}]"#;
        let (ask_user, _) = context
            .add_message(
                "tool".to_string(),
                choices.to_string(),
                None,
                None,
                Some(StepType::Observe),
                2,
                false,
                None,
                Some(json!({
                    "tool_call_id": "ask-user-1",
                    "tool_name": TOOL_ASK_USER,
                    "execution_status": "waiting",
                    "display_type": "choice"
                })),
            )
            .await
            .expect("failed to add waiting ask_user observation");

        let ask_user_idx = context
            .messages
            .iter()
            .position(|message| message.id == ask_user.id)
            .expect("waiting ask_user should be in runtime messages");
        assert!(
            !ContextManager::is_safe_pressure_compression_boundary(&context.messages, ask_user_idx),
            "an unanswered ask_user must not be a compression boundary"
        );

        context
            .compress(
                "<state_snapshot>compressed earlier analysis</state_snapshot>".to_string(),
                3,
                safe_boundary.id.expect("safe boundary id missing"),
            )
            .await
            .expect("compression should preserve the waiting tail");

        let persisted = store
            .get_workflow_snapshot(session_id)
            .expect("failed to load persisted transcript");
        let persisted_ask_user = persisted
            .messages
            .iter()
            .find(|message| message.id == ask_user.id)
            .expect("waiting ask_user must remain durable after compression");
        assert_eq!(persisted_ask_user.message, choices);
        assert_eq!(
            persisted_ask_user
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("tool_call_id"))
                .and_then(|value| value.as_str()),
            Some("ask-user-1")
        );
        assert_eq!(
            persisted_ask_user
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("execution_status"))
                .and_then(|value| value.as_str()),
            Some("waiting")
        );
        assert!(
            context
                .messages
                .iter()
                .any(|message| message.id == ask_user.id),
            "the compacted runtime context must retain the waiting ask_user tail"
        );
    }

    #[tokio::test]
    async fn active_pressure_candidate_defers_when_latest_safe_tool_batch_exceeds_budget() {
        let (_dir, store) = setup_store();
        let session_id = "session-active-pressure-oversized-tail";
        insert_workflow(&store, session_id);

        let mut context = ContextManager::new(
            session_id.to_string(),
            store,
            8_192,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid generator")),
        );
        context
            .add_message(
                "user".to_string(),
                "Continue the active task".to_string(),
                None,
                None,
                None,
                0,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add user message");
        context
            .add_message(
                "assistant".to_string(),
                "Compressible analysis before the latest tool batch".to_string(),
                None,
                None,
                Some(StepType::Think),
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add historical analysis");
        context
            .add_message(
                "assistant".to_string(),
                "Inspecting the oversized result".to_string(),
                None,
                None,
                Some(StepType::Think),
                1,
                false,
                None,
                Some(json!({
                    "tool_calls": [{
                        "id": "tool-oversized",
                        "function": { "name": "read_file" }
                    }]
                })),
            )
            .await
            .expect("failed to add assistant tool call");
        context
            .add_message(
                "tool".to_string(),
                "bounded tool observation".to_string(),
                None,
                None,
                Some(StepType::Observe),
                1,
                false,
                None,
                Some(json!({
                    "tool_call_id": "tool-oversized",
                    "tool_name": "read_file",
                    "execution_status": "completed",
                    "llm_content": "oversized observation ".repeat(4_000)
                })),
            )
            .await
            .expect("failed to add oversized tool result");

        assert!(
            context.build_pressure_compression_candidate().is_none(),
            "an oversized complete tail must defer instead of compressing older history"
        );
        let projected = context.get_messages_for_llm();
        let assistant_index = projected
            .iter()
            .position(|message| {
                message.role == "assistant"
                    && message
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata.get("tool_calls"))
                        .and_then(|value| value.as_array())
                        .is_some_and(|calls| {
                            calls.iter().any(|call| {
                                call.get("id").and_then(|value| value.as_str())
                                    == Some("tool-oversized")
                            })
                        })
            })
            .expect("assistant tool call must remain in the projection");
        let tool_result = projected
            .get(assistant_index + 1)
            .expect("paired tool result must remain after its assistant tool call");
        assert_eq!(tool_result.role, "tool");
        assert_eq!(
            tool_result
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("tool_call_id"))
                .and_then(|value| value.as_str()),
            Some("tool-oversized")
        );
        assert!(tool_result.message.contains("CONTEXT_PROJECTION_TRUNCATED"));
    }

    #[tokio::test]
    async fn compression_does_not_split_completion_from_remaining_tool_batch() {
        let (_dir, store) = setup_store();
        let session_id = "session-atomic-tool-batch-compression-test";
        insert_workflow(&store, session_id);

        let mut context = ContextManager::new(
            session_id.to_string(),
            store,
            128,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid generator")),
        );

        context
            .add_message(
                "user".to_string(),
                "Complete the task after inspecting all files".to_string(),
                None,
                None,
                None,
                0,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add user message");
        context
            .add_message(
                "assistant".to_string(),
                "Inspecting files and completing the task".to_string(),
                None,
                None,
                Some(StepType::Think),
                1,
                false,
                None,
                Some(json!({ "tool_calls": [
                    { "id": "tool-1", "function": { "name": "read_file" } },
                    { "id": "tool-2", "function": { "name": "read_file" } },
                    { "id": "tool-3", "function": { "name": "read_file" } },
                    { "id": "tool-4", "function": { "name": TOOL_COMPLETE_WORKFLOW } },
                    { "id": "tool-5", "function": { "name": "grep" } }
                ] })),
            )
            .await
            .expect("failed to add assistant tool batch");

        for tool_call_id in ["tool-1", "tool-2", "tool-3"] {
            context
                .add_message(
                    "tool".to_string(),
                    format!("result for {tool_call_id}"),
                    None,
                    None,
                    Some(StepType::Observe),
                    1,
                    false,
                    None,
                    Some(json!({
                        "tool_call_id": tool_call_id,
                        "tool_name": "read_file",
                        "execution_status": "completed"
                    })),
                )
                .await
                .expect("failed to add tool result");
        }

        let completion = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                Some(StepType::Observe),
                1,
                false,
                None,
                Some(json!({
                    "tool_call_id": "tool-4",
                    "tool_name": TOOL_COMPLETE_WORKFLOW,
                    "execution_status": "completed"
                })),
            )
            .await
            .expect("failed to add completion result")
            .0;

        assert!(
            !ContextManager::is_safe_pressure_compression_boundary(
                &context.messages,
                context.messages.len() - 1
            ),
            "a completion result must not make a partial assistant tool batch compressible"
        );

        context
            .add_message(
                "tool".to_string(),
                "full grep output".to_string(),
                None,
                None,
                Some(StepType::Observe),
                1,
                false,
                None,
                Some(json!({
                    "tool_call_id": "tool-5",
                    "tool_name": "grep",
                    "execution_status": "completed",
                    "llm_content": "reduced grep output"
                })),
            )
            .await
            .expect("failed to add final tool result");

        context
            .compress(
                "<state_snapshot>compressed partial batch</state_snapshot>".to_string(),
                2,
                completion.id.expect("completion id missing"),
            )
            .await
            .expect("failed to create incident-shaped compression summary");

        let llm_messages = context.get_messages_for_llm();
        assert!(
            llm_messages.iter().all(|message| message.role != "tool"),
            "the retained tail must not include an orphaned tool result"
        );
        assert!(
            llm_messages.iter().all(|message| message
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("tool_calls"))
                .and_then(|tool_calls| tool_calls.as_array())
                .is_none_or(Vec::is_empty)),
            "the projected context must not contain unresolved assistant tool calls"
        );
    }

    #[test]
    fn pressure_boundary_rejects_unidentified_or_malformed_tool_batches() {
        let message = |id: i64, role: &str, metadata: serde_json::Value| WorkflowMessage {
            id: Some(id),
            session_id: "unidentified-tool-batch".to_string(),
            role: role.to_string(),
            message: String::new(),
            reasoning: None,
            message_kind: "message".to_string(),
            message_subtype: None,
            segment_id: 1,
            source_event_type: None,
            metadata: Some(metadata),
            attached_context: None,
            step_type: None,
            step_index: 0,
            is_error: false,
            error_type: None,
            created_at: None,
        };
        let unidentified_batch = vec![
            message(
                1,
                "assistant",
                json!({"tool_calls": [{"function": {"name": "read_file"}}]}),
            ),
            message(
                2,
                "tool",
                json!({
                    "tool_call_id": "unmatched-result",
                    "tool_name": "read_file",
                    "execution_status": "completed"
                }),
            ),
        ];
        assert!(
            !ContextManager::is_safe_pressure_compression_boundary(&unidentified_batch, 1),
            "a tool batch without call IDs cannot prove that its retained tail is complete"
        );

        let malformed_batch = vec![message(
            3,
            "assistant",
            json!({"tool_calls": {"id": "not-an-array"}}),
        )];
        assert!(
            !ContextManager::is_safe_pressure_compression_boundary(&malformed_batch, 0),
            "malformed tool-call metadata must be treated as an unresolved protocol batch"
        );
    }

    #[tokio::test]
    async fn current_user_request_uses_work_segment_after_last_completion() {
        let (_dir, store) = setup_store();
        let session_id = "session-current-task-test";
        insert_workflow(&store, session_id);

        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context =
            ContextManager::new(session_id.to_string(), store.clone(), 4096, tsid_generator);

        let _ = context
            .add_message(
                "user".to_string(),
                "Initial task".to_string(),
                None,
                None,
                None,
                0,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add initial task");
        let _ = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add finish task");
        let _ = context
            .add_message(
                "assistant".to_string(),
                "Working on the next request".to_string(),
                None,
                None,
                None,
                2,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add assistant message");
        let _ = context
            .add_message(
                "user".to_string(),
                "Current task after finish".to_string(),
                None,
                None,
                None,
                3,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add current task");

        assert_eq!(
            context.current_user_request_since_last_completion(),
            "Current task after finish".to_string()
        );

        let segment = context.messages_since_last_completion();
        assert_eq!(segment.len(), 2);
        assert_eq!(
            segment.first().map(|message| message.role.as_str()),
            Some("assistant")
        );
        assert_eq!(
            segment.last().map(|message| message.role.as_str()),
            Some("user")
        );
    }

    #[test]
    fn retry_cooldown_stops_after_structured_completion_until_next_task() {
        let mut submitted = WorkflowMessage {
            id: Some(1),
            session_id: "retry-boundary".into(),
            role: "assistant".into(),
            message: "complete_workflow".into(),
            reasoning: None,
            message_kind: "content".into(),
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
        };
        assert!(!ContextManager::has_submitted_completion_for_current_task(&[submitted.clone()]));
        submitted.metadata = Some(json!({"tool_calls": [{"function": {"name": TOOL_COMPLETE_WORKFLOW}}]}));
        let mut observation = submitted.clone();
        observation.role = "tool".into();
        for status in ["rejected", "pending_approval"] {
            observation.metadata = Some(json!({"tool_name": TOOL_COMPLETE_WORKFLOW, "execution_status": status}));
            assert!(ContextManager::has_submitted_completion_for_current_task(&[submitted.clone(), observation.clone()]));
        }
        observation.metadata = Some(json!({"tool_name": TOOL_COMPLETE_WORKFLOW, "execution_status": "completed"}));
        assert!(!ContextManager::has_submitted_completion_for_current_task(&[submitted, observation]));
    }

    #[tokio::test]
    async fn rejected_completion_does_not_create_compression_boundary() {
        let (_dir, store) = setup_store();
        let session_id = "session-rejected-finish-task-test";
        insert_workflow(&store, session_id);

        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context =
            ContextManager::new(session_id.to_string(), store.clone(), 4096, tsid_generator);

        let _ = context
            .add_message(
                "user".to_string(),
                "Task".to_string(),
                None,
                None,
                None,
                0,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add task");

        let _ = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                Some(json!({
                    "tool_name": TOOL_COMPLETE_WORKFLOW,
                    "execution_status": "rejected",
                    "approval_status": "rejected"
                })),
            )
            .await
            .expect("failed to add rejected completion message");

        assert!(
            context.build_blocking_compression_candidate().is_none(),
            "rejected completion must not be treated as a successful compression boundary"
        );
    }

    #[test]
    fn approved_plan_summary_is_not_treated_as_compression_summary() {
        let approved_plan = WorkflowMessage {
            id: Some(1),
            session_id: "s".to_string(),
            role: "system".to_string(),
            message: "# APPROVED EXECUTION PLAN".to_string(),
            reasoning: None,
            message_kind: "summary".to_string(),
            message_subtype: Some("approved_plan".to_string()),
            segment_id: 1,
            source_event_type: None,
            metadata: Some(json!({
                "type": "summary",
                "subtype": "approved_plan",
                "plan_content": "do the work",
                "todo_content": "[]"
            })),
            attached_context: None,
            step_type: None,
            step_index: 0,
            is_error: false,
            error_type: None,
            created_at: None,
        };

        assert!(ContextManager::is_summary_message(&approved_plan));
        assert!(!ContextManager::is_compression_summary_message(
            &approved_plan
        ));
    }

    #[test]
    fn approved_plan_projection_hides_pre_approval_todos_from_execution() {
        let mut approved_plan = WorkflowMessage {
            id: Some(1),
            session_id: "s".to_string(),
            role: "system".to_string(),
            message: "# APPROVED EXECUTION PLAN".to_string(),
            reasoning: None,
            message_kind: "summary".to_string(),
            message_subtype: Some("approved_plan".to_string()),
            segment_id: 1,
            source_event_type: None,
            metadata: Some(json!({
                "type": "summary",
                "subtype": "approved_plan",
                "plan_content": "implement the approved change",
                "todo_content": "[{\"subject\":\"Research alternatives\",\"status\":\"completed\"}]"
            })),
            attached_context: None,
            step_type: None,
            step_index: 0,
            is_error: false,
            error_type: None,
            created_at: None,
        };

        let legacy_projection = ContextManager::approved_plan_context_projection(&approved_plan);
        assert!(legacy_projection.contains("<current_todo_list>"));
        assert!(!legacy_projection.contains("<pre_approval_todo_snapshot>"));

        approved_plan.metadata.as_mut().expect("metadata")["todo_scope"] = json!("pre_approval");
        let pre_approval_projection =
            ContextManager::approved_plan_context_projection(&approved_plan);
        assert!(!pre_approval_projection.contains("<pre_approval_todo_snapshot>"));
        assert!(!pre_approval_projection.contains("Research alternatives"));
        assert!(!pre_approval_projection.contains("<current_todo_list>"));
        assert!(pre_approval_projection.contains("switched to implementation"));
    }

    #[test]
    fn active_task_compression_preserves_execution_handoff_authority() {
        let message = |id: i64,
                       role: &str,
                       content: &str,
                       kind: &str,
                       subtype: Option<&str>,
                       metadata: Option<serde_json::Value>| WorkflowMessage {
            id: Some(id),
            session_id: "execution-compression".to_string(),
            role: role.to_string(),
            message: content.to_string(),
            reasoning: None,
            message_kind: kind.to_string(),
            message_subtype: subtype.map(str::to_string),
            segment_id: 2,
            source_event_type: None,
            metadata,
            attached_context: None,
            step_type: None,
            step_index: 0,
            is_error: false,
            error_type: None,
            created_at: None,
        };
        let messages = vec![
            message(1, "user", "Ship the fix", "message", None, None),
            message(
                2,
                "assistant",
                "Planning-only investigation",
                "message",
                None,
                None,
            ),
            message(
                3,
                "system",
                "# APPROVED EXECUTION PLAN",
                "summary",
                Some("approved_plan"),
                Some(json!({
                    "plan_content": "Edit the file and run tests",
                    "plan_file": ".cs/plan_test_tsid.md",
                    "todo_scope": "pre_approval"
                })),
            ),
            message(
                4,
                "tool",
                "Earlier implementation output",
                "message",
                None,
                Some(json!({"tool_name": "read_file"})),
            ),
            message(
                5,
                "system",
                "## Previous Context Snapshot\n{\"confirmed_facts\":[\"handoff marker one\",\"handoff marker two\"]}",
                "summary",
                Some("compression"),
                Some(json!({"compressed_until_message_id": 4})),
            ),
        ];

        let compacted = ContextManager::rebuild_compacted_messages(&messages, 4096);
        let retained_ids = compacted
            .iter()
            .filter_map(|message| message.id)
            .collect::<Vec<_>>();

        assert_eq!(retained_ids, vec![3, 5]);
        let execution_projection = ContextManager::approved_plan_execution_projection(&compacted)
            .expect("approved plan should remain the active execution boundary");
        assert_eq!(execution_projection.len(), 2);
        assert_eq!(execution_projection[0].id, Some(3));
        assert!(
            ContextManager::approved_plan_context_projection(&execution_projection[0])
                .contains("<plan_file>\n.cs/plan_test_tsid.md\n</plan_file>")
        );
        assert_eq!(execution_projection[1].id, Some(5));
        let handoff = execution_projection
            .iter()
            .find(|message| ContextManager::is_compression_summary_message(message))
            .expect("active execution projection should retain the compression handoff");
        assert!(handoff.message.contains("handoff marker one"));
        assert!(handoff.message.contains("handoff marker two"));
        assert!(execution_projection
            .iter()
            .all(|message| message.message != "Ship the fix"));
    }

    #[test]
    fn multi_round_active_task_compression_preserves_all_user_inputs_and_recent_tail() {
        let message = |id: i64,
                       role: &str,
                       content: &str,
                       kind: &str,
                       subtype: Option<&str>,
                       metadata: Option<serde_json::Value>| WorkflowMessage {
            id: Some(id),
            session_id: "multi-round-active-compression".to_string(),
            role: role.to_string(),
            message: content.to_string(),
            reasoning: None,
            message_kind: kind.to_string(),
            message_subtype: subtype.map(str::to_string),
            segment_id: 1,
            source_event_type: None,
            metadata,
            attached_context: None,
            step_type: None,
            step_index: 0,
            is_error: false,
            error_type: None,
            created_at: None,
        };
        let first_round = vec![
            message(
                1,
                "user",
                "Original long-running objective",
                "message",
                None,
                None,
            ),
            message(2, "assistant", "Old investigation", "message", None, None),
            message(
                3,
                "user",
                "Calibration: do not change the public API",
                "message",
                None,
                None,
            ),
            message(
                4,
                "assistant",
                "First safe checkpoint",
                "message",
                None,
                None,
            ),
            message(
                5,
                "system",
                "## Previous Context Snapshot\n{\"task_state\":{}}",
                "summary",
                Some("compression"),
                Some(json!({"compressed_until_message_id": 4})),
            ),
            message(
                6,
                "assistant",
                "Implementation progress",
                "message",
                None,
                None,
            ),
            message(
                7,
                "user",
                "Correction: verification must cover retries",
                "message",
                None,
                None,
            ),
            message(
                8,
                "assistant",
                "Second safe checkpoint",
                "message",
                None,
                None,
            ),
            message(
                9,
                "assistant",
                &format!("Recent uncompressed work {}", "x".repeat(1000)),
                "message",
                None,
                None,
            ),
        ];

        let max_tokens = 4_096;
        let first_compacted = ContextManager::rebuild_compacted_messages(&first_round, max_tokens);
        let (_dir, store) = setup_store();
        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context = ContextManager::new(
            "multi-round-active-compression".to_string(),
            store,
            max_tokens,
            tsid_generator,
        );
        context.messages = first_compacted;

        let (second_candidate, second_boundary_id) = context
            .build_pressure_compression_candidate()
            .expect("second pressure compression should find a safe boundary");
        let candidate_user_inputs = second_candidate
            .iter()
            .filter(|message| message.role == "user")
            .map(|message| message.message.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            candidate_user_inputs,
            vec![
                "Original long-running objective",
                "Calibration: do not change the public API"
            ],
            "the original task anchor and earlier calibration remain projection anchors"
        );
        assert_eq!(second_boundary_id, 6);
        assert!(
            second_candidate
                .iter()
                .all(|message| message.message != "Correction: verification must cover retries"),
            "a later user correction must remain in the raw tail instead of being duplicated into the handoff"
        );

        let mut second_round = context.messages.clone();
        second_round.push(message(
            10,
            "system",
            "## Previous Context Snapshot\n{\"task_state\":{}}",
            "summary",
            Some("compression"),
            Some(json!({"compressed_until_message_id": second_boundary_id})),
        ));
        context.messages = ContextManager::rebuild_compacted_messages(&second_round, max_tokens);

        let projection = context.projection_source_messages();
        let projection_ids = projection
            .iter()
            .filter_map(|message| message.id)
            .collect::<Vec<_>>();
        assert_eq!(projection_ids, vec![1, 3, 10, 7, 8, 9]);
        assert_eq!(
            projection
                .iter()
                .filter(|message| message.role == "user")
                .map(|message| message.message.as_str())
                .collect::<Vec<_>>(),
            vec![
                "Original long-running objective",
                "Calibration: do not change the public API",
                "Correction: verification must cover retries"
            ]
        );
        assert_eq!(
            projection
                .iter()
                .filter(|message| ContextManager::is_compression_summary_message(message))
                .count(),
            1,
            "only the latest summary should remain in the LLM projection"
        );
        assert!(projection
            .last()
            .is_some_and(|message| message.message.starts_with("Recent uncompressed work")));
    }

    #[tokio::test]
    async fn get_messages_for_llm_carries_forward_context_on_new_user_message() {
        let (_dir, store) = setup_store();
        let session_id = "session-llm-segment-test";
        insert_workflow(&store, session_id);

        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context =
            ContextManager::new(session_id.to_string(), store.clone(), 4096, tsid_generator);

        let _ = context
            .add_message(
                "user".to_string(),
                "First task".to_string(),
                None,
                None,
                None,
                0,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add first task");

        let _ = context
            .add_message(
                "assistant".to_string(),
                "First completion report".to_string(),
                None,
                None,
                Some(crate::workflow::react::types::StepType::Think),
                1,
                false,
                None,
                Some(json!({ "message_kind": "completion_report" })),
            )
            .await
            .expect("failed to add first completion report");

        let _ = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                2,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add finish task");

        let _ = context
            .add_message(
                "user".to_string(),
                "Second task".to_string(),
                None,
                None,
                None,
                3,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add second task");

        let llm_messages = context.get_messages_for_llm();
        let llm_contents = llm_messages
            .iter()
            .map(|message| message.message.as_str())
            .collect::<Vec<_>>();

        assert!(llm_contents
            .iter()
            .any(|content| content.contains("Second task")));
        assert!(llm_contents
            .iter()
            .any(|content| content.contains("First completion report")),
            "the assistant's previous completion report should remain in the LLM context to preserve continuity"
        );
    }

    #[tokio::test]
    async fn get_messages_for_llm_with_summary_keeps_only_latest_completed_task_and_current_task() {
        let (_dir, store) = setup_store();
        let session_id = "session-llm-summary-segment-test";
        insert_workflow(&store, session_id);

        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context =
            ContextManager::new(session_id.to_string(), store.clone(), 4096, tsid_generator);

        let _ = context
            .add_message(
                "user".to_string(),
                "Task one".to_string(),
                None,
                None,
                None,
                0,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add task one");
        let _ = context
            .add_message(
                "assistant".to_string(),
                "Task one completion report".to_string(),
                None,
                None,
                Some(crate::workflow::react::types::StepType::Think),
                1,
                false,
                None,
                Some(json!({ "message_kind": "completion_report" })),
            )
            .await
            .expect("failed to add task one report");
        let completion_one = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                2,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add task one completion")
            .0;

        let _ = context
            .add_message(
                "user".to_string(),
                "Task two".to_string(),
                None,
                None,
                None,
                3,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add task two");
        let _ = context
            .add_message(
                "assistant".to_string(),
                "Task two completion report".to_string(),
                None,
                None,
                Some(crate::workflow::react::types::StepType::Think),
                4,
                false,
                None,
                Some(json!({ "message_kind": "completion_report" })),
            )
            .await
            .expect("failed to add task two report");
        let completion_two = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                5,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add task two completion")
            .0;

        let _ = context
            .add_message(
                "user".to_string(),
                "Task three".to_string(),
                None,
                None,
                None,
                6,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add task three");
        let _ = context
            .add_message(
                "assistant".to_string(),
                "Task three completion report".to_string(),
                None,
                None,
                Some(crate::workflow::react::types::StepType::Think),
                7,
                false,
                None,
                Some(json!({ "message_kind": "completion_report" })),
            )
            .await
            .expect("failed to add task three report");
        let _completion_three = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                8,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add task three completion")
            .0;

        context
            .compress(
                "<state_snapshot>rolled up older work</state_snapshot>".to_string(),
                9,
                completion_two.id.expect("completion two id missing"),
            )
            .await
            .expect("compression should succeed");

        let _ = context
            .add_message(
                "user".to_string(),
                "Task four".to_string(),
                None,
                None,
                None,
                10,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add task four");

        let llm_messages = context.get_messages_for_llm();
        let llm_contents = llm_messages
            .iter()
            .map(|message| message.message.as_str())
            .collect::<Vec<_>>();

        assert!(llm_contents
            .iter()
            .any(|content| content.contains("Previous Context Snapshot")));
        assert!(llm_contents
            .iter()
            .any(|content| content.contains("Task three")));
        assert!(llm_contents
            .iter()
            .any(|content| content.contains("Task three completion report")));
        assert!(llm_contents
            .iter()
            .any(|content| content.contains("Task four")));
        assert!(llm_contents
            .iter()
            .any(|content| content.contains("Task one")));
        assert!(!llm_contents
            .iter()
            .any(|content| content.contains("Task one completion report")));
        assert!(!llm_contents
            .iter()
            .any(|content| content.contains("Task two completion report")));
        assert!(
            completion_one.id.is_some(),
            "sanity check: first completion should have a persisted id"
        );
    }

    #[test]
    fn sanitize_reasoning_content_removes_incomplete_think_wrappers() {
        let sanitized = ContextManager::sanitize_reasoning_content(Some(
            "<think>  analyze this first\nthen continue".to_string(),
        ));
        assert_eq!(
            sanitized.as_deref(),
            Some("analyze this first\nthen continue")
        );

        let sanitized_closed = ContextManager::sanitize_reasoning_content(Some(
            "<think>\nwrapped\n</think>".to_string(),
        ));
        assert_eq!(sanitized_closed.as_deref(), Some("wrapped"));
    }

    #[tokio::test]
    async fn tool_projection_prefers_llm_content_over_full_tool_message() {
        let (_dir, store) = setup_store();
        insert_workflow(&store, "tool_llm_projection");
        let mut context = ContextManager::new(
            "tool_llm_projection".to_string(),
            store,
            20_000,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid generator")),
        );

        context
            .add_message(
                "user".to_string(),
                "Investigate".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add user message");

        context
            .add_message(
                "assistant".to_string(),
                "Running shell command".to_string(),
                None,
                None,
                Some(StepType::Think),
                2,
                false,
                None,
                Some(json!({
                    "tool_calls": [{
                        "id": "tool-1",
                        "type": "function",
                        "function": { "name": "bash", "arguments": "{}" }
                    }]
                })),
            )
            .await
            .expect("failed to add assistant tool call");

        context
            .add_message(
                "tool".to_string(),
                "FULL SHELL OUTPUT".to_string(),
                None,
                None,
                Some(StepType::Observe),
                3,
                false,
                None,
                Some(json!({
                    "tool_call_id": "tool-1",
                    "tool_name": "bash",
                    "llm_content": "REDUCED SHELL OUTPUT"
                })),
            )
            .await
            .expect("failed to add tool message");

        let llm_messages = context.get_messages_for_llm();
        let llm_contents = llm_messages
            .iter()
            .map(|message| message.message.as_str())
            .collect::<Vec<_>>();

        assert!(llm_contents
            .iter()
            .any(|content| content.contains("REDUCED SHELL OUTPUT")));
        assert!(!llm_contents
            .iter()
            .any(|content| content.contains("FULL SHELL OUTPUT")));
    }

    #[tokio::test]
    async fn begin_new_task_segment_from_runtime_projection_keeps_latest_completed_context() {
        let (_dir, store) = setup_store();
        insert_workflow(&store, "new_task_segment_projection");
        let mut context = ContextManager::new(
            "new_task_segment_projection".to_string(),
            store,
            20_000,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid generator")),
        );

        context
            .add_message(
                "user".to_string(),
                "Original task".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add original task");

        context
            .add_message(
                "assistant".to_string(),
                "Original analysis".to_string(),
                None,
                None,
                Some(StepType::Think),
                2,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add original analysis");

        let completion = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                Some(StepType::Observe),
                3,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add completion")
            .0;
        assert!(completion.id.is_some(), "completion id should exist");

        context
            .begin_new_task_segment_from_runtime_projection()
            .await
            .expect("failed to begin new task segment");

        context
            .add_message(
                "user".to_string(),
                "Follow-up clarification".to_string(),
                None,
                None,
                None,
                4,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add follow-up");

        let llm_messages = context.get_messages_for_llm();
        let llm_contents = llm_messages
            .iter()
            .map(|message| message.message.as_str())
            .collect::<Vec<_>>();

        assert!(llm_contents
            .iter()
            .any(|content| content.contains("Original task")));
        assert!(llm_contents
            .iter()
            .any(|content| content.contains("Original analysis")));
        assert!(
            llm_contents
                .iter()
                .all(|content| !content.contains(TASK_FINISHED)),
            "completed tool responses without a paired assistant tool_call should not be replayed into the next task segment"
        );
        assert!(llm_contents
            .iter()
            .any(|content| content.contains("Follow-up clarification")));
    }

    #[tokio::test]
    async fn context_rebuild_drops_persisted_completion_draft_reminders() {
        let (_dir, store) = setup_store();
        let session_id = "completion_draft_projection";
        insert_workflow(&store, session_id);
        let mut context = ContextManager::new(
            session_id.to_string(),
            store,
            20_000,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid generator")),
        );

        context
            .add_message(
                "user".to_string(),
                "Original task".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add original task");
        context
            .add_message(
                "assistant".to_string(),
                "Completed the original task.\nVerified the focused checks passed.".to_string(),
                None,
                None,
                Some(StepType::Think),
                2,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add completion report");

        let reminder = "<SYSTEM_REMINDER>A completion report draft from your preceding response was captured. Call complete_workflow now.</SYSTEM_REMINDER>";
        context
            .add_message(
                "user".to_string(),
                reminder.to_string(),
                None,
                None,
                Some(StepType::Observe),
                3,
                false,
                None,
                Some(runtime_observation_metadata(
                    RuntimeObservationType::NoToolCall,
                    json!({ "llm_content": reminder }),
                )),
            )
            .await
            .expect("failed to add legacy persisted reminder");
        context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                Some(StepType::Observe),
                4,
                false,
                None,
                Some(json!({ "tool_name": TOOL_COMPLETE_WORKFLOW })),
            )
            .await
            .expect("failed to add successful completion");

        context
            .begin_new_task_segment_from_runtime_projection()
            .await
            .expect("failed to rebuild context");
        context
            .add_message(
                "user".to_string(),
                "Follow-up task".to_string(),
                None,
                None,
                None,
                5,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add follow-up task");

        let llm_messages = context.get_messages_for_llm();
        assert!(llm_messages
            .iter()
            .all(|message| !message.message.contains("completion report draft")));
        assert!(llm_messages
            .iter()
            .any(|message| message.message.contains("Follow-up task")));
    }

    #[test]
    fn language_detection_prose_excludes_reminders_and_injected_reference_blocks() {
        // A well-formed runtime note is removed and the user's own words survive.
        assert_eq!(
            ContextManager::strip_system_reminder_blocks(
                "修复这个按钮\n<SYSTEM_REMINDER>runtime note in English</SYSTEM_REMINDER>\n并补测试"
            ),
            "修复这个按钮\n\n并补测试"
        );

        // An unterminated reminder marks the remainder as runtime text, so its English
        // wording can never be judged as the user's prose.
        assert_eq!(
            ContextManager::strip_system_reminder_blocks(
                "帮我看看这段\n<SYSTEM_REMINDER>The runtime appended an unclosed note"
            ),
            "帮我看看这段\n"
        );

        // Injected reference blocks are not the user's wording: the mention text and the
        // user's own question stay, while referenced code and English prose do not.
        let content = "@src/app.vue 这个组件为什么卡顿？\n<file_content path=\"src/app.vue\">\nfn main() {}\n</file_content>\n<list_dir path=\"src\">\n- 1 KB app.vue\n</list_dir>\n<quoted-response>\nEarlier English answer\n</quoted-response>\n<img_detail>\nAn English image description\n</img_detail>";
        let prose = ContextManager::user_prose_for_language_detection(content);
        assert!(prose.contains("@src/app.vue 这个组件为什么卡顿？"));
        for excluded in [
            "fn main()",
            "1 KB app.vue",
            "Earlier English answer",
            "An English image description",
            "<file_content",
            "<list_dir",
            "<quoted-response",
            "<img_detail",
        ] {
            assert!(!prose.contains(excluded), "leaked {excluded} into {prose}");
        }
    }

    #[test]
    fn user_anchor_provenance_excludes_provider_user_observations_and_approved_plans() {
        let base = WorkflowMessage {
            id: Some(1),
            session_id: "provenance".to_string(),
            role: "user".to_string(),
            message: "Actual user question".to_string(),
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
        };
        assert!(ContextManager::is_user_authored_task_message(&base));

        let user_message_with_appended_reminder = WorkflowMessage {
            id: Some(5),
            message: "Continue with the implementation.\n<SYSTEM_REMINDER>This is a runtime segment note and not part of the user directive.</SYSTEM_REMINDER>".to_string(),
            ..base.clone()
        };
        assert!(ContextManager::is_user_authored_task_message(
            &user_message_with_appended_reminder
        ));
        let stripped = ContextManager::strip_system_reminder_blocks(
            &user_message_with_appended_reminder.message,
        );
        assert!(stripped.contains("Continue with the implementation."));
        assert!(!stripped.contains("This is a runtime segment note"));

        let runtime_observation = WorkflowMessage {
            id: Some(2),
            message: "Runtime-generated observation".to_string(),
            message_kind: "runtime_observation".to_string(),
            metadata: Some(runtime_observation_metadata(
                RuntimeObservationType::AuditRejected,
                json!({"llm_content": "review rejected"}),
            )),
            ..base.clone()
        };
        assert!(!ContextManager::is_user_authored_task_message(
            &runtime_observation
        ));

        let approved_plan = WorkflowMessage {
            id: Some(3),
            message: "# APPROVED EXECUTION PLAN".to_string(),
            message_subtype: Some("approved_plan".to_string()),
            ..base.clone()
        };
        assert!(!ContextManager::is_user_authored_task_message(
            &approved_plan
        ));

        let review_feedback = WorkflowMessage {
            id: Some(4),
            message: "review feedback".to_string(),
            metadata: Some(json!({"review_display_state": "final_review_rejected"})),
            ..base
        };
        assert!(!ContextManager::is_user_authored_task_message(
            &review_feedback
        ));
    }

    #[test]
    fn context_projection_drops_untyped_legacy_completion_draft_reminder() {
        let message = WorkflowMessage {
            id: Some(1),
            session_id: "session".to_string(),
            role: "user".to_string(),
            message: "<SYSTEM_REMINDER>A completion report draft was captured. Call complete_workflow now.</SYSTEM_REMINDER>".to_string(),
            reasoning: None,
            message_kind: "message".to_string(),
            message_subtype: None,
            segment_id: 1,
            source_event_type: None,
            metadata: None,
            attached_context: None,
            step_type: Some("observe".to_string()),
            step_index: 1,
            is_error: false,
            error_type: None,
            created_at: None,
        };

        assert!(ContextManager::is_transient_runtime_reminder(&message));
    }

    #[test]
    fn llm_boundary_filters_transient_reminder_from_existing_context_cache() {
        let (_dir, store) = setup_store();
        let mut context = ContextManager::new(
            "stale_context_cache".to_string(),
            store,
            20_000,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid generator")),
        );
        let reminder = "<SYSTEM_REMINDER>A completion report draft was captured. Call complete_workflow now.</SYSTEM_REMINDER>";
        context.ai_context_messages.push(WorkflowAiContextMessage {
            id: Some(1),
            session_id: context.session_id.clone(),
            segment_id: 5,
            role: "user".to_string(),
            message: reminder.to_string(),
            reasoning: None,
            message_kind: "message".to_string(),
            message_subtype: None,
            metadata: Some(runtime_observation_metadata(
                RuntimeObservationType::NoToolCall,
                json!({ "llm_content": reminder }),
            )),
            source_message_id: Some(41),
            created_at: None,
        });
        context.ai_context_messages.push(WorkflowAiContextMessage {
            id: Some(2),
            session_id: context.session_id.clone(),
            segment_id: 5,
            role: "user".to_string(),
            message: "Current task".to_string(),
            reasoning: None,
            message_kind: "message".to_string(),
            message_subtype: None,
            metadata: None,
            source_message_id: Some(42),
            created_at: None,
        });

        let messages = context.get_messages_for_llm();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].message, "Current task");
    }

    #[tokio::test]
    async fn get_messages_for_llm_keeps_only_latest_tool_message_per_tool_call_id() {
        let (_dir, store) = setup_store();
        insert_workflow(&store, "dedupe_tool_projection");
        let mut context = ContextManager::new(
            "dedupe_tool_projection".to_string(),
            store,
            20_000,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid generator")),
        );

        context
            .add_message(
                "user".to_string(),
                "Write the file".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add user message");

        context
            .add_message(
                "assistant".to_string(),
                "".to_string(),
                None,
                Some("Need to write the file".to_string()),
                Some(StepType::Think),
                2,
                false,
                None,
                Some(json!({
                    "tool_calls": [{
                        "id": "tool_write",
                        "type": "function",
                        "function": {
                            "name": "write_file",
                            "arguments": "{}"
                        }
                    }]
                })),
            )
            .await
            .expect("failed to add assistant tool call");

        context
            .add_message(
                "tool".to_string(),
                "Preview payload".to_string(),
                None,
                None,
                Some(StepType::Observe),
                3,
                false,
                None,
                Some(json!({
                    "tool_call_id": "tool_write",
                    "tool_name": "write_file",
                    "approval_status": "pending"
                })),
            )
            .await
            .expect("failed to add preview tool message");

        context
            .add_message(
                "tool".to_string(),
                "{\"bytes_written\":128}".to_string(),
                None,
                None,
                Some(StepType::Observe),
                4,
                false,
                None,
                Some(json!({
                    "tool_call_id": "tool_write",
                    "tool_name": "write_file",
                    "approval_status": "approved"
                })),
            )
            .await
            .expect("failed to add final tool message");

        let llm_messages = context.get_messages_for_llm();
        let tool_messages = llm_messages
            .iter()
            .filter(|message| message.role == "tool")
            .collect::<Vec<_>>();

        assert_eq!(tool_messages.len(), 1);
        assert_eq!(
            tool_messages[0]
                .metadata
                .as_ref()
                .and_then(|meta| meta.get("tool_call_id"))
                .and_then(|value| value.as_str()),
            Some("tool_write")
        );
        assert!(tool_messages[0].message.contains("bytes_written"));
    }

    #[tokio::test]
    async fn get_messages_for_llm_drops_orphan_tool_messages_even_with_llm_content() {
        let (_dir, store) = setup_store();
        insert_workflow(&store, "orphan_tool_projection");
        let mut context = ContextManager::new(
            "orphan_tool_projection".to_string(),
            store,
            20_000,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid generator")),
        );

        context
            .add_message(
                "user".to_string(),
                "Continue".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add user message");

        context
            .add_message(
                "assistant".to_string(),
                "I am thinking.".to_string(),
                None,
                None,
                Some(StepType::Think),
                2,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add assistant message");

        context
            .add_message(
                "tool".to_string(),
                "late tool result".to_string(),
                None,
                None,
                Some(StepType::Observe),
                3,
                false,
                None,
                Some(json!({
                    "tool_call_id": "tool_late",
                    "tool_name": "read_file",
                    "llm_content": "This result must not be sent without its tool call."
                })),
            )
            .await
            .expect("failed to add orphan tool message");

        let llm_messages = context.get_messages_for_llm();
        assert!(llm_messages.iter().all(|message| message.role != "tool"));
    }

    #[tokio::test]
    async fn get_messages_for_llm_strips_unresolved_assistant_tool_calls() {
        let (_dir, store) = setup_store();
        insert_workflow(&store, "dangling_assistant_tool_call");
        let mut context = ContextManager::new(
            "dangling_assistant_tool_call".to_string(),
            store,
            20_000,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid generator")),
        );

        context
            .add_message(
                "user".to_string(),
                "Finish the task".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add user message");

        context
            .add_message(
                "assistant".to_string(),
                "".to_string(),
                None,
                Some("Submitting completion".to_string()),
                Some(StepType::Think),
                2,
                false,
                None,
                Some(json!({
                    "tool_calls": [{
                        "id": "tool_finish",
                        "type": "function",
                        "function": {
                            "name": "complete_workflow",
                            "arguments": "{}"
                        }
                    }]
                })),
            )
            .await
            .expect("failed to add dangling assistant tool call");

        context
            .add_message(
                "user".to_string(),
                "Start the next task".to_string(),
                None,
                None,
                None,
                3,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add next task message");

        let llm_messages = context.get_messages_for_llm();
        let assistant = llm_messages
            .iter()
            .find(|message| message.role == "assistant")
            .expect("assistant message should remain for reasoning continuity");
        assert!(
            assistant
                .metadata
                .as_ref()
                .and_then(|meta| meta.get("tool_calls"))
                .is_none(),
            "unresolved assistant tool_calls should be stripped from projection"
        );
    }

    #[tokio::test]
    async fn get_messages_for_llm_keeps_resolved_tool_calls_when_batch_is_partially_unresolved() {
        let (_dir, store) = setup_store();
        insert_workflow(&store, "partially_resolved_tool_calls");
        let mut context = ContextManager::new(
            "partially_resolved_tool_calls".to_string(),
            store,
            20_000,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid generator")),
        );

        context
            .add_message(
                "user".to_string(),
                "Continue".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add user message");

        context
            .add_message(
                "assistant".to_string(),
                "Working through the next checks.".to_string(),
                None,
                None,
                Some(StepType::Think),
                2,
                false,
                None,
                Some(json!({
                    "tool_calls": [
                        {
                            "id": "tool_done_1",
                            "type": "function",
                            "function": {
                                "name": "todo_update",
                                "arguments": "{}"
                            }
                        },
                        {
                            "id": "tool_missing",
                            "type": "function",
                            "function": {
                                "name": "todo_update",
                                "arguments": "{}"
                            }
                        },
                        {
                            "id": "tool_done_2",
                            "type": "function",
                            "function": {
                                "name": "grep",
                                "arguments": "{}"
                            }
                        }
                    ]
                })),
            )
            .await
            .expect("failed to add assistant tool call");

        context
            .add_message(
                "tool".to_string(),
                "first result".to_string(),
                None,
                None,
                Some(StepType::Observe),
                3,
                false,
                None,
                Some(json!({
                    "tool_call_id": "tool_done_1",
                    "tool_name": "todo_update",
                    "approval_status": "completed"
                })),
            )
            .await
            .expect("failed to add first tool result");

        context
            .add_message(
                "tool".to_string(),
                "third result".to_string(),
                None,
                None,
                Some(StepType::Observe),
                4,
                false,
                None,
                Some(json!({
                    "tool_call_id": "tool_done_2",
                    "tool_name": "grep",
                    "approval_status": "completed"
                })),
            )
            .await
            .expect("failed to add third tool result");

        context
            .add_message(
                "assistant".to_string(),
                "Next turn".to_string(),
                None,
                None,
                Some(StepType::Think),
                5,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add trailing assistant");

        let llm_messages = context.get_messages_for_llm();
        let assistant = llm_messages
            .iter()
            .find(|message| {
                message.role == "assistant" && message.message.contains("Working through")
            })
            .expect("assistant message should remain");

        let tool_calls = assistant
            .metadata
            .as_ref()
            .and_then(|meta| meta.get("tool_calls"))
            .and_then(|value| value.as_array())
            .expect("resolved tool calls should remain");

        let projected_ids = tool_calls
            .iter()
            .filter_map(|tool_call| tool_call.get("id").and_then(|value| value.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(projected_ids, vec!["tool_done_1", "tool_done_2"]);

        let projected_tool_ids = llm_messages
            .iter()
            .filter(|message| message.role == "tool")
            .filter_map(|message| {
                message
                    .metadata
                    .as_ref()
                    .and_then(|meta| meta.get("tool_call_id"))
                    .and_then(|value| value.as_str())
            })
            .collect::<Vec<_>>();
        assert_eq!(projected_tool_ids, vec!["tool_done_1", "tool_done_2"]);
    }

    #[tokio::test]
    async fn get_messages_for_llm_hides_runtime_observations_marked_hidden() {
        let (_dir, store) = setup_store();
        insert_workflow(&store, "hidden_runtime_observation");
        let mut context = ContextManager::new(
            "hidden_runtime_observation".to_string(),
            store,
            20_000,
            Arc::new(TsidGenerator::new(1).expect("failed to create tsid generator")),
        );

        context
            .add_message(
                "user".to_string(),
                "Investigate".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add user message");

        context
            .add_message(
                "tool".to_string(),
                "<SYSTEM_REMINDER>Internal note</SYSTEM_REMINDER>".to_string(),
                None,
                None,
                Some(StepType::Observe),
                2,
                false,
                None,
                Some(json!({
                    "message_kind": "runtime_observation",
                    "observation_type": "generic_reminder",
                    "llm_visibility": "hide",
                    "ui_visibility": "show"
                })),
            )
            .await
            .expect("failed to add hidden runtime observation");

        let llm_messages = context.get_messages_for_llm();
        assert_eq!(llm_messages.len(), 1);
        assert_eq!(llm_messages[0].role, "user");
    }

    #[tokio::test]
    async fn compression_omits_unpaired_complete_workflow_tool_response_from_llm_context() {
        let (_dir, store) = setup_store();
        let session_id = "compress-tool-response-test";
        insert_workflow(&store, session_id);

        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context =
            ContextManager::new(session_id.to_string(), store.clone(), 4096, tsid_generator);

        // --- Task 1: complete ---
        let _ = context
            .add_message(
                "user".to_string(),
                "task 1".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("add user");
        let _ = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                2,
                false,
                None,
                Some(json!({
                    "tool_call_id": "tool_complete_1",
                    "tool_name": TOOL_COMPLETE_WORKFLOW,
                    "execution_status": "completed",
                    "approval_status": "approved"
                })),
            )
            .await
            .expect("add task1 completion")
            .0;

        // --- Task 2: complete ---
        let _ = context
            .add_message(
                "user".to_string(),
                "task 2".to_string(),
                None,
                None,
                None,
                3,
                false,
                None,
                None,
            )
            .await
            .expect("add user");
        let completion_2 = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                4,
                false,
                None,
                Some(json!({
                    "tool_call_id": "tool_complete_2",
                    "tool_name": TOOL_COMPLETE_WORKFLOW,
                    "execution_status": "completed",
                    "approval_status": "approved"
                })),
            )
            .await
            .expect("add task2 completion")
            .0;

        // --- Task 3: complete with assistant having tool_calls ---
        let _ = context
            .add_message(
                "user".to_string(),
                "task 3".to_string(),
                None,
                None,
                None,
                5,
                false,
                None,
                None,
            )
            .await
            .expect("add user");
        // Simulate assistant calling complete_workflow
        let tool_call_id = "tool_complete_3";
        let _ = context
            .add_message(
                "assistant".to_string(),
                "".to_string(),
                None,
                Some("reasoning text".to_string()),
                None,
                6,
                false,
                None,
                Some(json!({
                    "tool_calls": [{
                        "id": tool_call_id,
                        "type": "function",
                        "function": {
                            "name": TOOL_COMPLETE_WORKFLOW,
                            "arguments": "{\"summary\":\"done\"}"
                        }
                    }]
                })),
            )
            .await
            .expect("add assistant");
        let _completion_3 = context
            .add_message(
                "tool".to_string(),
                "Completed".to_string(),
                None,
                None,
                None,
                7,
                false,
                None,
                Some(json!({
                    "tool_call_id": tool_call_id,
                    "tool_name": TOOL_COMPLETE_WORKFLOW,
                    "execution_status": "completed",
                    "approval_status": "approved"
                })),
            )
            .await
            .expect("add task3 tool response");

        // --- New user message triggers task boundary compression ---
        let _ = context
            .add_message(
                "user".to_string(),
                "new task".to_string(),
                None,
                None,
                None,
                8,
                false,
                None,
                None,
            )
            .await
            .expect("add new user");

        // Verify compression candidate exists and stops at correct boundary
        let candidate = context.build_task_boundary_compression_candidate();
        assert!(candidate.is_some(), "should have 3+ completions for rollup");
        let (candidate_msgs, compressed_until_id) = candidate.unwrap();
        assert_eq!(
            candidate_msgs.last().and_then(|m| m.id),
            completion_2.id,
            "compression should stop at second-to-last completion"
        );

        // Run compression
        context
            .compress(
                "<state_snapshot>compressed</state_snapshot>".to_string(),
                99,
                compressed_until_id,
            )
            .await
            .expect("compression should succeed");

        // ===== THE KEY CHECK =====
        // After compression, the latest task's complete_workflow
        // tool response may remain in ai_context_messages for transcript durability,
        // but it must not be replayed to the LLM without a paired assistant tool_call.

        let tool_in_ai_ctx = context.ai_context_messages.iter().any(|m| {
            m.role == "tool"
                && m.metadata
                    .as_ref()
                    .and_then(|meta| meta.get("tool_call_id").and_then(|v| v.as_str()))
                    == Some(tool_call_id)
        });

        assert!(
            tool_in_ai_ctx,
            "complete_workflow tool response should remain in ai_context_messages for durable transcript state"
        );

        // Also check that the assistant with tool_calls has its tool response right after
        let llm_messages = context.get_messages_for_llm();
        let assistant_pos = llm_messages.iter().position(|m| {
            m.role == "assistant"
                && m.metadata
                    .as_ref()
                    .and_then(|meta| meta.get("tool_calls").and_then(|tc| tc.as_array()))
                    .is_some_and(|tc| {
                        tc.iter()
                            .any(|t| t.get("id").and_then(|v| v.as_str()) == Some(tool_call_id))
                    })
        });
        assert!(
            assistant_pos.is_some(),
            "assistant with tool_calls should be in LLM messages"
        );
        let assistant_pos = assistant_pos.unwrap();
        let tool_after = &llm_messages[assistant_pos + 1];
        assert_eq!(tool_after.role, "tool");
        assert_eq!(
            tool_after
                .metadata
                .as_ref()
                .and_then(|meta| meta.get("tool_call_id").and_then(|v| v.as_str())),
            Some(tool_call_id)
        );
    }

    #[tokio::test]
    async fn current_segment_user_messages_and_approved_plan_are_preserved() {
        let (_dir, store) = setup_store();
        let session_id = "session-final-review-payload-test";
        insert_workflow(&store, session_id);

        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context =
            ContextManager::new(session_id.to_string(), store.clone(), 4096, tsid_generator);

        let _ = context
            .add_message(
                "user".to_string(),
                "Initial request".to_string(),
                Some("Image OCR: error screenshot mentions final review".to_string()),
                None,
                None,
                0,
                false,
                None,
                Some(json!({
                    "attachments": [{
                        "kind": "image",
                        "name": "review.png"
                    }]
                })),
            )
            .await
            .expect("failed to add initial user");
        let _ = context
            .add_message(
                "system".to_string(),
                "# APPROVED EXECUTION PLAN".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                Some(json!({
                    "type": "summary",
                    "subtype": "approved_plan",
                    "plan_content": "1. do work\n2. verify work"
                })),
            )
            .await
            .expect("failed to add approved plan");
        let _ = context
            .add_message(
                "user".to_string(),
                "Additional constraint".to_string(),
                None,
                None,
                None,
                2,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add follow-up user");
        let _ = context
            .add_message(
                "user".to_string(),
                "".to_string(),
                Some("Image caption: reviewer toggle disabled".to_string()),
                None,
                None,
                3,
                false,
                None,
                Some(json!({
                    "attachments": [{
                        "kind": "image",
                        "name": "toggle.png"
                    }]
                })),
            )
            .await
            .expect("failed to add attachment-only user");

        let user_messages = context.current_user_messages_since_last_completion();
        assert_eq!(user_messages.len(), 3);
        assert_eq!(user_messages[0].message, "Initial request");
        assert_eq!(
            user_messages[0].attached_context.as_deref(),
            Some("Image OCR: error screenshot mentions final review")
        );
        assert_eq!(
            user_messages[0]
                .metadata
                .as_ref()
                .and_then(|metadata| metadata["attachments"][0]["name"].as_str()),
            Some("review.png")
        );
        assert_eq!(user_messages[1].message, "Additional constraint");
        assert_eq!(user_messages[2].message, "");
        assert_eq!(
            user_messages[2].attached_context.as_deref(),
            Some("Image caption: reviewer toggle disabled")
        );
        assert_eq!(
            user_messages[2]
                .metadata
                .as_ref()
                .and_then(|metadata| metadata["attachments"][0]["name"].as_str()),
            Some("toggle.png")
        );
        assert_eq!(
            context.current_approved_plan_since_last_completion(),
            Some("1. do work\n2. verify work".to_string())
        );
    }

    #[tokio::test]
    async fn detected_language_metadata_statically_appends_language_directive() {
        let (_dir, store) = setup_store();
        let session_id = "session-language-directive-test";
        insert_workflow(&store, session_id);

        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context =
            ContextManager::new(session_id.to_string(), store.clone(), 4096, tsid_generator);

        let _ = context
            .add_message(
                "user".to_string(),
                "帮我修复登录问题".to_string(),
                None,
                None,
                None,
                0,
                false,
                None,
                Some(json!({"detected_language": "中文"})),
            )
            .await
            .expect("failed to add user message");

        let llm_messages = context.get_messages_for_llm();
        let user_message = llm_messages
            .iter()
            .find(|message| message.role == "user")
            .expect("projected user message");
        assert!(user_message.message.contains("<user_query>"));
        assert!(user_message.message.contains("帮我修复登录问题"));
        assert!(user_message.message.contains("Respond strictly in 中文"));
        assert!(user_message.message.contains("<SYSTEM_REMINDER>"));
    }

    #[tokio::test]
    async fn begin_execution_segment_uses_transcript_authority_for_approved_plan_anchor() {
        let (_dir, store) = setup_store();
        let session_id = "session-approved-plan-anchor-test";
        insert_workflow(&store, session_id);

        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context =
            ContextManager::new(session_id.to_string(), store.clone(), 4096, tsid_generator);

        let _ = context
            .add_message(
                "user".to_string(),
                "Ship the fix".to_string(),
                None,
                None,
                None,
                0,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add user");
        let _ = context
            .add_message(
                "assistant".to_string(),
                "Planning investigation".to_string(),
                None,
                None,
                Some(StepType::Think),
                1,
                false,
                None,
                Some(json!({
                    "tool_calls": [{
                        "id": "tool_planning_read",
                        "function": {"name": "read_file", "arguments": "{}"}
                    }]
                })),
            )
            .await
            .expect("failed to add planning assistant");
        let _ = context
            .add_message(
                "tool".to_string(),
                "Planning-only file contents".to_string(),
                None,
                None,
                Some(StepType::Observe),
                1,
                false,
                None,
                Some(json!({
                    "tool_call_id": "tool_planning_read",
                    "tool_name": "read_file"
                })),
            )
            .await
            .expect("failed to add planning observation");
        let _ = context
            .add_message(
                "user".to_string(),
                "Keep the change narrowly scoped".to_string(),
                None,
                None,
                None,
                2,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add user refinement");
        let _ = context
            .add_message(
                "system".to_string(),
                "# APPROVED EXECUTION PLAN".to_string(),
                None,
                None,
                None,
                3,
                false,
                None,
                Some(json!({
                    "type": "summary",
                    "subtype": "approved_plan",
                    "plan_content": "1. edit files\n2. run tests",
                    "todo_content": "[{\"subject\":\"Inspect implementation options\",\"status\":\"completed\"}]",
                    "todo_scope": "pre_approval"
                })),
            )
            .await
            .expect("failed to add approved plan");

        context
            .begin_execution_segment_from_approved_plan()
            .await
            .expect("execution segment should start from durable transcript authority");

        assert_eq!(context.ai_context_messages.len(), 1);
        assert_eq!(
            context.ai_context_messages[0].message_subtype.as_deref(),
            Some("approved_plan")
        );
        assert_eq!(context.ai_context_messages[0].role, "user");
        assert!(context.ai_context_messages[0]
            .message
            .contains("<approved_plan>\n1. edit files\n2. run tests\n</approved_plan>"));
        assert!(!context.ai_context_messages[0]
            .message
            .contains("Inspect implementation options"));
        assert!(context.ai_context_messages.iter().all(|message| !message
            .message
            .contains("Ship the fix")
            && !message.message.contains("Keep the change narrowly scoped")
            && !message.message.contains("Planning-only")));

        let _ = context
            .add_message(
                "tool".to_string(),
                "# Approved Plan".to_string(),
                None,
                None,
                Some(StepType::Observe),
                4,
                false,
                None,
                Some(json!({
                    "tool_call_id": "tool_submit_plan",
                    "tool_name": "submit_plan",
                    "approval_status": "approved"
                })),
            )
            .await
            .expect("failed to append approval observation");

        assert_eq!(context.ai_context_messages.len(), 1);
        assert_eq!(
            context.ai_context_messages[0].message_subtype.as_deref(),
            Some("approved_plan")
        );

        let mut recovered = ContextManager::new(
            session_id.to_string(),
            store,
            4096,
            Arc::new(TsidGenerator::new(2).expect("failed to create recovery tsid")),
        );
        recovered
            .load_history()
            .await
            .expect("execution projection should recover from durable transcript");
        assert_eq!(recovered.ai_context_messages.len(), 1);
        assert!(recovered.ai_context_messages[0]
            .message
            .contains("<approved_plan>"));
        assert!(recovered.ai_context_messages.iter().all(|message| {
            !message.message.contains("Ship the fix")
                && !message.message.contains("Keep the change narrowly scoped")
                && !message.message.contains("Planning-only")
        }));
    }

    #[tokio::test]
    async fn manual_clear_context_drops_orphaned_tool_responses_from_llm_projection() {
        let (_dir, store) = setup_store();
        let session_id = "manual-clear-orphan-tool-projection";
        insert_workflow(&store, session_id);

        let tsid_generator = Arc::new(TsidGenerator::new(1).expect("failed to create tsid"));
        let mut context =
            ContextManager::new(session_id.to_string(), store.clone(), 4096, tsid_generator);

        let _ = context
            .add_message(
                "user".to_string(),
                "task 1".to_string(),
                None,
                None,
                None,
                1,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add user");
        let _ = context
            .add_message(
                "assistant".to_string(),
                "".to_string(),
                None,
                Some("submit completion".to_string()),
                None,
                2,
                false,
                None,
                Some(json!({
                    "tool_calls": [{
                        "id": "tool_complete_before_clear",
                        "type": "function",
                        "function": {
                            "name": TOOL_COMPLETE_WORKFLOW,
                            "arguments": "{\"summary\":\"done\"}"
                        }
                    }]
                })),
            )
            .await
            .expect("failed to add assistant tool call");
        let _ = context
            .add_message(
                "tool".to_string(),
                TASK_FINISHED.to_string(),
                None,
                None,
                None,
                3,
                false,
                None,
                Some(json!({
                    "tool_call_id": "tool_complete_before_clear",
                    "tool_name": TOOL_COMPLETE_WORKFLOW,
                    "execution_status": "completed",
                    "approval_status": "approved"
                })),
            )
            .await
            .expect("failed to add completion tool response");

        context
            .begin_manual_clear_context_segment(4)
            .await
            .expect("manual clear context should succeed");

        let _ = context
            .add_message(
                "user".to_string(),
                "task 2".to_string(),
                None,
                None,
                None,
                5,
                false,
                None,
                None,
            )
            .await
            .expect("failed to add post-clear user");

        let llm_messages = context.get_messages_for_llm();

        assert!(
            llm_messages.iter().all(|message| message.role != "tool"),
            "manual clear context should prevent orphaned pre-clear tool responses from being replayed to the LLM"
        );
        assert!(
            llm_messages.iter().all(|message| {
                message.role != "assistant"
                    || message
                        .metadata
                        .as_ref()
                        .and_then(|meta| meta.get("tool_calls"))
                        .is_none()
            }),
            "manual clear context should prevent replaying assistant tool_calls whose responses are outside the active segment"
        );
        assert_eq!(
            llm_messages
                .iter()
                .filter(|message| message.role == "user")
                .map(|message| message.message.as_str())
                .collect::<Vec<_>>(),
            vec!["<user_query>\ntask 2\n</user_query>"],
            "manual clear context should scope LLM projection to the active post-clear segment"
        );
    }
}
