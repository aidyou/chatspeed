//! Wire adapters preserve opaque metadata and compatibility-route casing.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{path::PathBuf, time::Instant};

/// Standalone observer arguments; discovery never implies runtime startup.
#[derive(Clone, clap::Parser)]
pub struct Options {
    #[arg(long)]
    pub discovery: Option<PathBuf>,
    #[arg(long)]
    pub metrics: Option<PathBuf>,
    #[arg(long)]
    pub demo: bool,
}

#[derive(Clone, Copy)]
pub enum AutomationAction {
    Enable,
    Disable,
    Run,
    Delete,
}

#[derive(Clone, Deserialize)]
pub struct AutomationRun {
    pub status: String,
    pub scheduled_for: String,
}

#[derive(Clone, Deserialize)]
pub struct AutomationSummary {
    pub automation_id: String,
    pub title: String,
    pub enabled: bool,
}

/// Matches the selectable primary agents, including legacy records without a role.
pub fn default_workflow_agent(agents: &[Value]) -> Option<&Value> {
    agents.iter().find(|agent| {
        agent["role"].as_str().is_none_or(|role| role == "primary")
            && agent["disabled"].as_bool() != Some(true)
            && agent["id"].as_str().is_some_and(|id| !id.is_empty())
    })
}

/// An enabled audit can always be turned off, even after its reviewer is removed.
pub fn can_toggle_final_audit(enabled: bool, parent_id: Option<&str>, agents: &[Value]) -> bool {
    enabled || parent_id.is_some_and(|id| {
        agents.iter().any(|agent| {
            let model = agent.get("actModel").filter(|model| !model.is_null())
                .unwrap_or(&agent["models"]["act"]);
            agent["role"] == "child"
                && agent["parent_agent_id"].as_str().or_else(|| agent["parentAgentId"].as_str()) == Some(id)
                && agent["sub_agent_role"].as_str().or_else(|| agent["subAgentRole"].as_str()) == Some("final_reviewer")
                && agent["disabled"].as_bool() != Some(true)
                && model["model"].as_str().is_some_and(|name| !name.trim().is_empty())
                && (model["id"].is_i64() || model["id"].as_str().is_some_and(|id| !id.trim().is_empty()))
        })
    })
}

/// Minimal read-only workflow projection.
#[derive(Clone, Default, Deserialize)]
pub struct Session {
    pub id: String,
    #[serde(default, deserialize_with = "deserialize_session_title")]
    pub title: String,
    #[serde(default)]
    pub user_query: String,
    #[serde(default)]
    pub status: String,
    /// Agent configuration: the list route serializes it as a JSON string, the
    /// snapshot route as an object once it has been normalized in memory.
    #[serde(default)]
    pub agent_config: Value,
    #[serde(default)]
    pub is_automation_run: bool,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

/// The runtime serializes workflows without a generated title as `null`.
fn deserialize_session_title<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

impl Session {
    /// Vue shows the title, then the user query, then the untitled placeholder.
    pub fn heading(&self) -> String {
        match self.title.trim() {
            "" => self.user_query.trim().to_owned(),
            title => title.to_owned(),
        }
    }

    /// The primary authorized root, used for the badge and the row subtitle.
    pub fn primary_root(&self) -> Option<String> {
        roots_from(Some(&self.agent_config)).into_iter().next()
    }
}

/// Authorized roots of a workflow payload.
///
/// The workflow row and its snapshot both carry `agent_config`; it arrives as a
/// JSON string from the list route and as an object from the snapshot route.
pub fn workflow_roots(workflow: &Value) -> Vec<String> {
    let direct = workflow
        .get("allowedPaths")
        .or_else(|| workflow.get("allowed_paths"))
        .or_else(|| workflow.get("agentConfig"))
        .or_else(|| workflow.get("agent_config"));
    roots_from(direct)
}

fn roots_from(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(roots)) => roots
            .iter()
            .filter_map(Value::as_str)
            .map(normalize_root)
            .filter(|root| !root.is_empty())
            .collect(),
        // `agent_config` is a serialized agent config, so its roots are nested.
        Some(Value::String(config)) => serde_json::from_str::<Value>(config)
            .ok()
            .and_then(|config| {
                config
                    .get("allowedPaths")
                    .or_else(|| config.get("allowed_paths"))
                    .cloned()
            })
            .map(|roots| roots_from(Some(&roots)))
            .unwrap_or_default(),
        Some(config @ Value::Object(_)) => config
            .get("allowedPaths")
            .or_else(|| config.get("allowed_paths"))
            .map(|roots| roots_from(Some(roots)))
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Preserve filesystem roots while trimming redundant directory separators.
pub fn normalize_root(path: &str) -> String {
    let trimmed = path.trim_end_matches(std::path::is_separator);
    if trimmed.is_empty() || (cfg!(windows) && trimmed.ends_with(':')) {
        path.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Folder name of a root path, as Vue renders it in the badge and the selector.
pub fn root_name(path: &str) -> &str {
    path.rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .unwrap_or(path)
}

/// One child of a directory in the authorized-path tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub git_status: Option<String>,
}

/// Durable transcript row; aliases exist only at the HTTP compatibility boundary.
///
/// The authoritative columns (`messageKind`, `stepType`, ...) stay outside
/// `metadata`, so the native list must read them to find snapshots, completion
/// reports and hidden observations.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Message {
    pub id: i64,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub message: String,
    pub reasoning: Option<String>,
    #[serde(default, alias = "messageKind")]
    pub message_kind: String,
    #[serde(default, alias = "messageSubtype")]
    pub message_subtype: Option<String>,
    #[serde(default, alias = "stepType")]
    pub step_type: Option<String>,
    #[serde(default, alias = "stepIndex")]
    pub step_index: i64,
    #[serde(default, alias = "segmentId")]
    pub segment_id: i64,
    #[serde(default, alias = "isError")]
    pub is_error: bool,
    #[serde(default, alias = "errorType")]
    pub error_type: Option<String>,
    #[serde(default)]
    pub metadata: Value,
}

/// Bounded history response, either a snapshot or the older-message adapter.
#[derive(Default, Deserialize)]
pub struct Page {
    #[serde(skip)]
    pub fetched_from: Option<Instant>,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub workflow: Value,
    #[serde(default)]
    pub messages: Vec<Message>,
    #[serde(default, alias = "beforeMessageId", alias = "messageWindowBeforeId")]
    pub message_window_before_id: Option<String>,
    #[serde(default, alias = "hiddenEarlierMessageCount")]
    pub hidden_earlier_message_count: usize,
    /// Runtime execution context: wait reason, awaiting tool call, pending tools.
    #[serde(default, alias = "executionContext")]
    pub execution_context: Value,
    #[serde(default, alias = "canRewindTail")]
    pub can_rewind_tail: bool,
    #[serde(default, alias = "tailRewindKind")]
    pub tail_rewind_kind: Option<String>,
    #[serde(default, alias = "hasLiveSession")]
    pub has_live_session: bool,
}

/// UI requests use generations to invalidate all old-selection results.
pub enum Command {
    DesktopMenu(chatspeed_runtime_client::desktop_menu::Action),
    ApprovalBatch {
        session: String,
        tool_ids: Vec<String>,
    },
    SetSound {
        chime: crate::chimes::Chime,
        muted: bool,
    },
    Metrics(crate::metrics::Metrics, Option<PathBuf>),
    Select {
        generation: u64,
        id: String,
    },
    Older {
        generation: u64,
        id: String,
        before: String,
    },
    /// A typed workflow signal (`user_message`, `approval`, `continue`, ...).
    SubmitQueuedMessage {
        generation: u64,
        session: String,
        queue_id: String,
        signal: Value,
    },
    RemoveQueuedMessage {
        generation: u64,
        session: String,
        queue_id: String,
        requested: Instant,
    },
    SubmitTurn {
        generation: u64,
        session: String,
        client_id: String,
        signal: Value,
    },
    Signal {
        id: String,
        signal: Value,
    },
    ManualCompress {
        session: String,
        requested: Instant,
    },
    Rewind {
        generation: u64,
        session: String,
    },
    EditSession {
        session: String,
        title: Option<String>,
    },
    ListAutomations,
    ReadEfficiency {
        session: String,
        reply: tokio::sync::oneshot::Sender<Result<Value, String>>,
    },
    ListChatHubs(tokio::sync::oneshot::Sender<Result<Value, String>>),
    ListAutomationRuns(String),
    ActOnAutomation { id: String, action: AutomationAction },
    CreateAutomation(Value),
    AnalyzeImages {
        target: Value,
        query: String,
        paths: Vec<std::path::PathBuf>,
        reply: tokio::sync::oneshot::Sender<Option<String>>,
    },
    ReadAutomation { id: String, reply: tokio::sync::oneshot::Sender<Result<Value, String>> },
    DraftAutomation { id: String, body: Value, reply: tokio::sync::oneshot::Sender<Result<Value, String>> },
    ApplyAutomation(Value),
    Stop {
        id: String,
    },
    /// Resumes a stopped but continuable workflow, the way Vue's Continue
    /// button starts the session before falling back to a `continue` signal.
    Resume {
        session: String,
        agent_id: Option<String>,
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    /// Creates a session and starts it with the first prompt.
    StartNew {
        agent_id: Option<String>,
        prompt: String,
        attached_context: Option<String>,
        metadata: Option<Value>,
        allowed_paths: Option<Vec<String>>,
        planning_mode: bool,
        final_audit: Option<bool>,
        unlimited_retry: bool,
    },
    /// Changes only the workflow's authorized roots, including in a live session.
    SetAllowedPaths {
        session: String,
        paths: Vec<String>,
    },
    /// Creates an empty workflow, Vue's new-task dialog target.
    CreateWorkflow {
        agent_id: Option<String>,
        allowed_paths: Option<Value>,
        final_audit: Option<bool>,
        inherited_agent_config: Option<String>,
        unlimited_retry: bool,
    },
    /// Lists one directory for the authorized-path tree.
    ListDir {
        generation: u64,
        path: String,
    },
    /// Reloads the agents, models and skills the composer selectors list.
    Catalogue,
    /// Fetches the native and MCP tool catalogue on demand.
    Tools,
    /// Switches the selected workflow to another primary agent.
    SetAgent {
        session: String,
        agent: String,
    },
    /// Replaces the workflow's per-slot model configs.
    SetModelConfig {
        generation: u64,
        session: String,
        configs: Value,
    },
    /// Changes the workflow's sandbox execution mode and scheme.
    SetSandbox {
        session: String,
        mode: String,
        scheme: Option<String>,
    },
    /// Starts a new context frame so later turns ignore earlier history.
    ClearContext {
        generation: u64,
        session: String,
    },
    /// Toggles automatic rollup compression for the workflow.
    SetAutoCompress {
        session: String,
        enabled: bool,
    },
    /// Toggles additional model retry batches for this session.
    SetUnlimitedRetry {
        session: String,
        enabled: bool,
    },
    /// Toggles the final audit pass for the workflow.
    SetFinalAudit {
        session: String,
        enabled: bool,
    },
    /// Sets the workflow's tool approval level (`default`, `smart`, `full`).
    SetApprovalLevel {
        session: String,
        level: String,
    },
    /// Toggles planning mode through the workflow phase.
    SetPlanning {
        session: String,
        enabled: bool,
    },
    /// Replaces the workflow's personality (execution style).
    SetPersonality {
        session: String,
        personality: String,
    },
    /// Enables skills and selects the workflow's skill names.
    SetSkills {
        session: String,
        enabled: bool,
        selected: Vec<String>,
    },
    /// Saves the full workflow config and acknowledges its shell-policy field.
    SetShellRules {
        session: String,
        config: Value,
    },
    /// Replaces the workflow's effective agent config (tools, MCP, plan approval).
    SetAgentConfig {
        session: String,
        config: Value,
    },
    /// Searches the authorized roots for the `@` file panel.
    SearchFiles {
        request: u64,
        paths: Vec<String>,
        query: String,
    },
}

/// Ordered, bounded background-to-UI handoff; payloads are never logged.
pub struct Update {
    pub generation: u64,
    pub queued: Instant,
    pub queue_depth: usize,
    pub kind: UpdateKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManualCompressionEvent {
    Running,
    Applied,
    Unavailable,
    Stopped,
}

impl ManualCompressionEvent {
    pub fn from_payload(event: &Value) -> Option<Self> {
        match event["type"].as_str()? {
            "compression_status" => Some(if event["is_compressing"].as_bool()? {
                Self::Running
            } else {
                Self::Stopped
            }),
            "compression_applied" => Some(Self::Applied),
            "notification" if event["code"] == "manual_compression_unavailable" => Some(Self::Unavailable),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub enum ManualCompressionError {
    NotSent,
    Rejected(Option<String>),
    Unconfirmed,
}

/// Do not surface backend request URLs in workflow failure feedback, even if
/// an older runtime includes one in its user-message projection.
pub(crate) fn workflow_error_detail(detail: &str) -> Option<&str> {
    let detail = detail.trim();
    (!detail.is_empty() && !detail.contains("://")).then_some(detail)
}

/// Small presentation updates from the subscription that stays live while switching chats.
pub enum WorkflowReminder {
    Retry { attempt: u64, total: u64, seconds: u32, kind: String, summary: String },
    RetryCooldown { total: u64, retry_at_ms: u64 },
    Notification { warning: bool, message: String },
    Activity,
    EndRetry,
}

impl WorkflowReminder {
    pub fn from_payload(event: &Value) -> Option<Self> {
        match event["type"].as_str()? {
            "retry_cooldown" => {
                let total = event["total_attempts"].as_u64()?;
                let retry_at_ms = event["retry_at_ms"].as_u64()?;
                (total > 0 && retry_at_ms > 0).then_some(Self::RetryCooldown { total, retry_at_ms })
            }
            "retry_status" => {
                let seconds = u32::try_from(event["next_retry_in_seconds"].as_u64()?).ok()?;
                if seconds == 0 {
                    return Some(Self::EndRetry);
                }
                let attempt = event["attempt"].as_u64()?;
                let total = event["total_attempts"].as_u64()?;
                (attempt > 0 && attempt <= total).then(|| Self::Retry {
                    attempt, total, seconds,
                    kind: event["error_kind"].as_str().filter(|kind| !kind.is_empty()
                        && kind.len() <= 40 && kind.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
                        .unwrap_or("unknown").to_ascii_lowercase(),
                    summary: workflow_error_detail(event["error_summary"].as_str().unwrap_or_default())
                        .unwrap_or_default().chars().take(160).collect(),
                })
            }
            "notification" => {
                if ManualCompressionEvent::from_payload(event).is_some() {
                    return None;
                }
                let warning = match event["category"].as_str()? {
                    "warning" => true,
                    "error" => false,
                    _ => return None,
                };
                let message = workflow_error_detail(event["message"].as_str()?)?;
                Some(Self::Notification { warning, message: message.chars().take(4096).collect() })
            }
            "state" if event["state"].as_str().is_some_and(|state| {
                crate::chimes::terminal(state) || matches!(state, "stopping" | "stopped")
            }) => Some(Self::EndRetry),
            "chunk" | "reasoning_chunk" if event["content"].as_str().is_some_and(crate::presentation::has_visible_text) => Some(Self::Activity),
            "message" if matches!(event["role"].as_str(), Some("assistant" | "tool"))
                && event["metadata"]["ui_visibility"] != "hide"
                && (event["role"] == "tool"
                    || event["is_error"] == true
                    || event["metadata"]["is_error"] == true
                    || event["error_type"].as_str().is_some_and(|kind| !kind.is_empty())
                    || ["content", "reasoning"].into_iter().any(|field| {
                        event[field].as_str().is_some_and(crate::presentation::has_visible_text)
                    })
                    || event["metadata"]["tool_calls"].as_array().is_some_and(|calls| !calls.is_empty())) => Some(Self::Activity),
            "tool_started" | "tool_completed" | "tool_failed" | "approval_requested" | "confirm" => Some(Self::Activity),
            _ => None,
        }
    }
}

#[cfg(test)]
#[test]
fn workflow_reminder_routes_only_the_tagged_compression_warning_to_compression() {
    use serde_json::json;

    let mut notification = json!({"type":"notification","category":"warning", "message":"Provider is busy"});
    assert_eq!(ManualCompressionEvent::from_payload(&notification), None);
    assert!(matches!(WorkflowReminder::from_payload(&notification), Some(WorkflowReminder::Notification { warning: true, .. })));
    notification["message"] = json!("当前没有可安全压缩的上下文片段");
    assert_eq!(ManualCompressionEvent::from_payload(&notification), None);
    notification["code"] = json!("manual_compression_unavailable");
    notification["message"] = json!("Localized text can change");
    assert_eq!(ManualCompressionEvent::from_payload(&notification), Some(ManualCompressionEvent::Unavailable));
    assert!(WorkflowReminder::from_payload(&notification).is_none());
    notification["code"] = serde_json::Value::Null;
    notification["category"] = json!("info");
    assert!(WorkflowReminder::from_payload(&notification).is_none());
    assert!(WorkflowReminder::from_payload(&json!({"type":"chunk","content":" \u{200b}"})).is_none());
    assert!(matches!(WorkflowReminder::from_payload(&json!({"type":"state","state":"cancelled"})), Some(WorkflowReminder::EndRetry)));
}

/// Control messages share the reliable queue with text deltas.
pub enum UpdateKind {
    ConfigSaved {
        session: String,
        key: &'static str,
        result: Result<Value, String>,
    },
    SettingsChanged {
        session: String,
        key: &'static str,
        result: Result<(), String>,
    },
    TodayCost(f64),
    Rewound(Result<bool, String>),
    SessionEdited {
        session: String,
        title: Option<String>,
        result: Result<(), String>,
    },
    Automations(Result<Vec<AutomationSummary>, String>),
    AutomationRuns(String, Result<Vec<AutomationRun>, String>),
    AutomationCreated(Result<(), String>),
    Sessions(Vec<Session>),
    WorkflowCreated(Result<String, String>),
    Snapshot(Page),
    Older(Page),
    TurnUnconfirmed { client_id: String, message: String },
    QueueRemovalUnconfirmed { queue_id: String, requested: Instant, message: String },
    QueueSubmissionFailed {
        queue_id: String,
        message: String,
    },
    Event(Value),
    RunningTools(Vec<(Value, Option<Instant>)>),
    WorkflowReminder {
        session: String,
        through: Option<i64>,
        event: WorkflowReminder,
    },
    CompressionEvent {
        session: String,
        instance: String,
        sequence: u64,
        event: ManualCompressionEvent,
    },
    ManualCompressionResponse {
        session: String,
        requested: Instant,
        result: Result<(), ManualCompressionError>,
    },
    Decisions {
        owner: String,
        pending: Vec<crate::chimes::PendingDecision>,
        reminder: Option<crate::chimes::Reminder>,
    },
    Connected(bool),
    /// Runtime configuration (`get_all_config`) for locale and appearance.
    Config(Value, Instant),
    SoundSaved {
        chime: crate::chimes::Chime,
        muted: bool,
        saved: bool,
    },
    DesktopMenuUnavailable,
    Reconnect,
    Reset,
    DecodeUs(u64),
    /// A session the runtime accepted and started for the first prompt.
    Opened(String),
    StartFailed(String),
    /// A child session snapshot for an expanded sub-agent card.
    Child(u64, String, Box<UpdateKind>),
    /// A user-action failure worth showing above the composer.
    Error(String),
    /// A user-action success worth showing above the composer.
    ContextCleared(Result<Value, String>),
    ModelsSaved(Result<Value, String>),
    /// Agent, model and skill catalogues for the composer selectors.
    Catalogue {
        agents: Vec<Value>,
        models: Vec<Value>,
        skills: Vec<Value>,
        schemes: Vec<Value>,
    },
    /// Native and MCP tools for the configuration panels.
    Tools(Vec<Value>),
    /// Files matching the `@` query, keyed by the query they answered.
    Files {
        request: u64,
        files: Vec<Value>,
    },
    /// Children of a directory the authorized-path tree expanded.
    Dir {
        path: String,
        entries: Vec<DirEntry>,
        error: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn final_audit_requires_a_configured_reviewer_for_the_actual_parent() {
        let agents = vec![
            json!({"id":"disabled", "role":"primary", "disabled":true}),
            json!({"id":"child", "role":"child"}),
            json!({"id":"legacy"}),
            json!({"id":"other", "role":"primary"}),
            json!({"role":"child", "parent_agent_id":"legacy",
                "sub_agent_role":"final_reviewer", "models":{"act":{"id":0,"model":"review"}}}),
            json!({"role":"child", "parentAgentId":"other", "disabled":true,
                "subAgentRole":"final_reviewer", "actModel":{"id":2,"model":"review"}}),
            json!({"role":"child", "parent_agent_id":"unconfigured",
                "sub_agent_role":"final_reviewer", "models":{"act":{"id":2,"model":""}}}),
        ];
        let default = default_workflow_agent(&agents).and_then(|agent| agent["id"].as_str());
        assert_eq!(default, Some("legacy"));
        assert!(can_toggle_final_audit(false, default, &agents));
        assert!(!can_toggle_final_audit(false, Some("other"), &agents));
        assert!(!can_toggle_final_audit(false, Some("unconfigured"), &agents));
        assert!(!can_toggle_final_audit(false, None, &agents));
        assert!(can_toggle_final_audit(true, Some("other"), &[]));
    }

    #[test]
    fn session_list_accepts_null_and_missing_titles() {
        let sessions: Vec<Session> = serde_json::from_value(json!([
            { "id": "s1", "title": null, "user_query": "Fix the build" },
            { "id": "s2", "title": "Build notes" },
            { "id": "s3" }
        ]))
        .expect("workflow titles are optional");

        assert_eq!(sessions.len(), 3);
        assert_eq!(sessions[0].heading(), "Fix the build");
        assert_eq!(sessions[1].heading(), "Build notes");
        assert_eq!(sessions[2].heading(), "");
    }

    #[test]
    fn roots_come_from_the_serialized_agent_config() {
        let session: Session = serde_json::from_value(json!({
            "id": "s1",
            "title": "",
            "user_query": "Fix the build",
            "status": "executing",
            "agent_config": "{\"allowedPaths\":[\"/work/app/\",\"/work/docs\"]}",
        }))
        .expect("session");
        assert_eq!(session.primary_root().as_deref(), Some("/work/app"));
        assert_eq!(session.heading(), "Fix the build");
        assert_eq!(root_name("/work/app"), "app");

        // The snapshot route hands the config over as an object.
        assert_eq!(
            workflow_roots(&json!({"agent_config": {"allowedPaths": ["/work/lib"]}})),
            vec!["/work/lib".to_owned()]
        );
        assert_eq!(
            workflow_roots(&json!({"allowedPaths": ["/work/top"]})),
            vec!["/work/top".to_owned()]
        );
        assert!(workflow_roots(&json!({"status": "completed"})).is_empty());
    }

    #[test]
    fn untitled_sessions_have_no_heading() {
        let session = Session {
            id: "s2".into(),
            ..Session::default()
        };
        assert_eq!(session.heading(), "");
        assert!(session.primary_root().is_none());
    }
}
