//! Independent loopback `/control/v1` HTTP/JSON + SSE control plane.
//!
//! This server is deliberately separate from the legacy static-file router and
//! from ccproxy (INV-5): it binds its own `127.0.0.1:0` listener, uses its own
//! bearer token from the discovery document, and never shares routes, CORS or
//! credentials with the other HTTP surfaces.
//!
//! Startup is non-fatal for the desktop app: if the control plane cannot bind
//! or publish its discovery document, the failure is logged (without secrets)
//! and the desktop workflow keeps working (INV-8).

use super::auth;
use super::discovery::{self, ControlPlaneDiscovery, CONTROL_PLANE_HOST, CONTROL_PROTOCOL_VERSION};
use super::dto::{self, MetaResponse};
use super::sse;
use crate::capability::mcp_service::McpServerView;
use crate::db::{Agent, Mcp};
use crate::mcp::client::McpStatus;
use crate::workflow::react::application::{ApplicationError, WorkflowApplicationService};
#[cfg(feature = "plugin-service")]
use axum::body::Body;
use axum::extract::{Path, Query, State};
#[cfg(feature = "plugin-service")]
use axum::http::header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chatspeed_contracts::workflow::{
    WorkflowCreateRequest, WorkflowEventsQuery, WorkflowStartRequest,
};
#[cfg(all(test, not(feature = "desktop")))]
use chatspeed_contracts::ClientCapabilityStatus;
#[cfg(not(feature = "desktop"))]
use chatspeed_contracts::{ClientLease, ClientLeaseRequest, ClientLeaseResponse};
#[cfg(not(feature = "desktop"))]
use chatspeed_contracts::{
    RuntimeShutdownRequest, RUNTIME_CLIENT_HEADER, RUNTIME_CODE_INSTANCE_MISMATCH,
    RUNTIME_CODE_LEASE_INVALID, RUNTIME_CODE_NOT_CONFIRMED, RUNTIME_LEASE_HEADER,
};
use lru::LruCache;
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
#[cfg(not(feature = "desktop"))]
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

/// Maximum request body size accepted by the ordinary management routes.
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Maximum request body size for the routes that legitimately carry a large
/// payload: the runtime chat surface, workflow create/signal, and the
/// workflow/data compatibility command routes.
///
/// A desktop chat turn or a workflow message can embed base64 image DataURLs,
/// so these routes need headroom beyond the 1 MiB management default. The bound
/// stays explicit and finite, so a single request can never allocate without
/// limit. It is deliberately not the global default: an ordinary management
/// route must still reject anything over 1 MiB.
pub(crate) const LARGE_PAYLOAD_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Maximum response body the idempotency replay cache will retain.
///
/// Mutations such as `add_message` echo content, so their replay body needs the
/// same headroom as an accepted large request. This bound is independent of the
/// request policy and the completed cache also has a total byte budget.
const IDEMPOTENCY_RESPONSE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Total completed response-body bytes retained across the LRU cache.
const IDEMPOTENCY_CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;

/// Maximum number of completed idempotency results retained for replay.
const IDEMPOTENCY_CACHE_SIZE: usize = 1024;

/// Service name the desktop in-process control plane reports on `/meta`.
///
/// A standalone runtime reports its own identity through
/// [`RuntimeControlPlane::service_name`], so a client can reject the desktop
/// control plane as the wrong endpoint instead of silently speaking to it.
pub const DESKTOP_SERVICE_NAME: &str = "chatspeed-workflow-control-plane";

/// The durable journal scope of a mutation that arrived over `/control/v1`.
///
/// The scope is part of the idempotency unique key, so a CLI retry and a
/// desktop click with the same key are deliberately different operations.
pub(crate) const ACTOR_SCOPE_CONTROL_PLANE: &str = "control-plane";

/// A completed idempotent mutation result.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct IdempotencyDone {
    status: StatusCode,
    body: String,
}

/// A completed result retained for sequential replay.
#[derive(Clone)]
struct DoneEntry {
    body_hash: u64,
    result: IdempotencyDone,
}

/// An in-flight reservation.
///
/// The watch channel retains the result once published, so subscribers that
/// attach at any time — before or after publication — observe it. The
/// reservation lives outside the bounded replay cache and can never be
/// evicted while executing.
pub(crate) struct InFlightReservation {
    body_hash: u64,
    result: watch::Sender<Option<IdempotencyDone>>,
}

/// Reservation outcome for an idempotent mutation.
pub(crate) enum Reservation {
    /// This request must execute the mutation and publish the result.
    Execute(Arc<InFlightReservation>),
    /// An identical mutation is in flight; wait for its single result.
    Wait(watch::Receiver<Option<IdempotencyDone>>),
    /// A completed identical mutation: replay without executing.
    Replay(IdempotencyDone),
    /// Same key with a different body.
    Conflict,
}

/// Instance-local idempotency tracker.
///
/// Both entry count and retained body bytes bound the completed replay cache;
/// in-flight reservations remain separate so eviction never duplicates an
/// executing mutation.
///
/// In-flight reservations live in a dedicated map outside the bounded replay
/// cache, so they can never be evicted while executing. `reserve` and
/// `complete` are synchronous and therefore atomic with respect to each other:
/// no concurrent or subsequent caller can observe an intermediate state
/// between result publication and cache completion.
pub(crate) struct IdempotencyTracker {
    in_flight: std::sync::Mutex<HashMap<String, Arc<InFlightReservation>>>,
    done: std::sync::Mutex<LruCache<String, DoneEntry>>,
    done_max_bytes: usize,
}

impl IdempotencyTracker {
    fn lock_in_flight(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, Arc<InFlightReservation>>> {
        self.in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_done(&self) -> std::sync::MutexGuard<'_, LruCache<String, DoneEntry>> {
        self.done
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn new(done_capacity: usize) -> Self {
        Self {
            in_flight: std::sync::Mutex::new(HashMap::new()),
            done: std::sync::Mutex::new(LruCache::new(
                NonZeroUsize::new(done_capacity).unwrap_or(NonZeroUsize::MIN),
            )),
            done_max_bytes: IDEMPOTENCY_CACHE_MAX_BYTES,
        }
    }

    /// Reserves the key or attaches to an existing identical reservation.
    ///
    /// Holds the in-flight lock across check-and-insert so two concurrent
    /// first-time requests cannot both reserve. The done cache is only read
    /// under that lock; `complete` never holds both locks at once, so the
    /// nesting order (`in_flight` → `done`) cannot deadlock.
    pub(crate) fn reserve(&self, key: &str, body_hash: u64) -> Reservation {
        let mut in_flight = self.lock_in_flight();
        if let Some(existing) = in_flight.get(key).cloned() {
            if existing.body_hash != body_hash {
                return Reservation::Conflict;
            }
            return Reservation::Wait(existing.result.subscribe());
        }

        {
            let mut done = self.lock_done();
            if let Some(entry) = done.get(key) {
                if entry.body_hash == body_hash {
                    return Reservation::Replay(entry.result.clone());
                }
                return Reservation::Conflict;
            }
        }

        let (result, _) = watch::channel(None);
        let reservation = Arc::new(InFlightReservation { body_hash, result });
        in_flight.insert(key.to_string(), reservation.clone());
        Reservation::Execute(reservation)
    }

    /// Publishes the result to the reservation. `send_replace` retains the
    /// value even when no receiver exists yet, so a duplicate that subscribes
    /// at any later moment (before release) observes it instead of hanging.
    pub(crate) fn publish(&self, reservation: &InFlightReservation, done: &IdempotencyDone) {
        reservation.result.send_replace(Some(done.clone()));
    }

    /// Stores the result for bounded sequential replay and releases the
    /// in-flight reservation.
    pub(crate) fn finish(
        &self,
        key: &str,
        reservation: &Arc<InFlightReservation>,
        done: IdempotencyDone,
    ) {
        {
            let mut cache = self.lock_done();
            let mut retained_bytes: usize =
                cache.iter().map(|(_, entry)| entry.result.body.len()).sum();
            while retained_bytes + done.body.len() > self.done_max_bytes {
                let Some((_, evicted)) = cache.pop_lru() else {
                    break;
                };
                retained_bytes -= evicted.result.body.len();
            }
            cache.put(
                key.to_string(),
                DoneEntry {
                    body_hash: reservation.body_hash,
                    result: done,
                },
            );
        }
        self.release(key, reservation);
    }

    /// Publishes the result and completes the reservation. Both steps are
    /// synchronous, so no concurrent or subsequent caller can observe an
    /// intermediate state between publication and cache completion.
    pub(crate) fn complete(
        &self,
        key: &str,
        reservation: &Arc<InFlightReservation>,
        done: IdempotencyDone,
    ) {
        self.publish(reservation, &done);
        self.finish(key, reservation, done);
    }

    /// Releases an in-flight reservation without a result (executor failure or
    /// panic). Waiters observe `None` and map it to a stable internal error
    /// instead of hanging. `send_replace` retains the `None` so late
    /// subscribers also observe the terminal state.
    pub(crate) fn abort(&self, key: &str, reservation: &Arc<InFlightReservation>) {
        reservation.result.send_replace(None);
        self.release(key, reservation);
    }

    fn release(&self, key: &str, reservation: &Arc<InFlightReservation>) {
        let mut in_flight = self.lock_in_flight();
        if in_flight
            .get(key)
            .map(|current| Arc::ptr_eq(current, reservation))
            .unwrap_or(false)
        {
            in_flight.remove(key);
        }
    }
}

/// Aborts the in-flight reservation on early return or panic so waiters
/// observe a stable failure instead of hanging.
struct InFlightGuard {
    tracker: Arc<IdempotencyTracker>,
    key: String,
    operation: String,
    reservation: Arc<InFlightReservation>,
    defused: bool,
}

impl InFlightGuard {
    fn defuse(mut self) {
        self.defused = true;
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if !self.defused {
            log::warn!(
                "[ControlPlane][phase=idempotency][operation={}] Aborting in-flight mutation without result key={}",
                self.operation,
                self.key
            );
            self.tracker.abort(&self.key, &self.reservation);
        }
    }
}

/// Runtime-only control-plane extension.
///
/// Compiled only for a desktop-free runtime build. The desktop in-process
/// control plane serves exactly its previous routes and identity, so nothing in
/// this module is linked into the desktop process.
#[cfg(not(feature = "desktop"))]
mod runtime_extension {
    use super::*;

    /// Lease lifecycle failure surfaced by a [`RuntimeControlPlane`].
    ///
    /// The canonical server maps these to the same stable status codes and error
    /// envelope the rest of the control plane uses, so the runtime never needs
    /// its own HTTP layer to expose the client lease routes.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum RuntimeLeaseError {
        /// The lease request was malformed (e.g. an empty client id).
        InvalidInput(String),
        /// No active lease exists for the client.
        NotFound(String),
        /// The runtime is quiescing and refuses the registration.
        Stopping(String),
    }

    /// Coordinated shutdown failure surfaced by a [`RuntimeControlPlane`].
    ///
    /// Kept separate from [`RuntimeLeaseError`] because a shutdown has its own
    /// stable codes: it is refused for a stale instance, an unconfirmed request
    /// or a missing lease proof.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum RuntimeShutdownError {
        /// The request named a different instance than the live one.
        InstanceMismatch { expected: String, actual: String },
        /// The request did not carry an explicit confirmation.
        NotConfirmed,
        /// The caller has no live lease.
        LeaseInvalid(String),
        /// A shutdown is already in flight and the caller asked to restart one.
        AlreadyStopping,
    }

    /// Runtime-owned extension injected into the single canonical control
    /// plane.
    ///
    /// A standalone runtime process supplies this so the same server that
    /// serves the workflow/capability/automation routes also serves the
    /// client-lease lifecycle the runtime owns, and reports the runtime's own
    /// service identity on `/meta`.
    pub trait RuntimeControlPlane: Send + Sync + 'static {
        /// Service name reported by `GET /control/v1/meta`.
        fn service_name(&self) -> &str;

        /// Registers (or replaces) a client lease.
        fn register_lease(
            &self,
            request: &ClientLeaseRequest,
        ) -> Result<ClientLeaseResponse, RuntimeLeaseError>;

        /// Extends an existing, non-expired lease.
        fn renew_lease(
            &self,
            client_id: &str,
            lease_id: &str,
        ) -> Result<ClientLeaseResponse, RuntimeLeaseError>;

        /// Resolves a live lease for a `(client_id, lease_id)` proof.
        ///
        /// The runtime resolves its own lease record, so a client bridge can
        /// prove identity without ever trusting a body-supplied kind. An
        /// expired or mismatched lease resolves to [`RuntimeLeaseError`].
        fn validate_lease(
            &self,
            client_id: &str,
            lease_id: &str,
        ) -> Result<ClientLease, RuntimeLeaseError>;

        /// Releases a lease.
        fn release_lease(&self, client_id: &str, lease_id: &str) -> Result<(), RuntimeLeaseError>;

        /// Releases the desktop lease and checks whether shutdown can start now.
        fn release_lease_for_desktop_exit(
            &self,
            client_id: &str,
            lease_id: &str,
        ) -> Result<Option<crate::lifecycle::ShutdownHandoff>, RuntimeLeaseError> {
            self.release_lease(client_id, lease_id)?;
            Ok(None)
        }

        /// Reads the authoritative runtime lifecycle status.
        ///
        /// The daemon assembles the phase, the admission gate's epoch/active
        /// count, the live lease count and the automation keep-alive summary, so
        /// a client observes the same authority the shutdown coordinator acts on.
        fn runtime_status(&self) -> chatspeed_contracts::RuntimeStatusDto;

        /// Validates the coordinated-shutdown proof without starting the exit.
        ///
        /// The handler validates the proof *before* it consults the idempotency
        /// cache, so a replayed `202` is still backed by a currently valid
        /// instance, confirmation and lease instead of replaying an acceptance
        /// whose lease has since expired or been released.
        fn validate_shutdown_proof(
            &self,
            client_id: &str,
            lease_id: &str,
            request: &chatspeed_contracts::RuntimeShutdownRequest,
        ) -> Result<(), RuntimeShutdownError>;

        /// Requests a coordinated shutdown.
        ///
        /// The gate is closed synchronously and the accepted operation is
        /// returned with a [`crate::lifecycle::ShutdownHandoff`] the handler
        /// holds until it has returned the `202`; the shutdown worker is released
        /// once that hand-off drops. The lease proof is resolved by the runtime
        /// authority, so a bearer-only client cannot stop the runtime.
        fn request_shutdown(
            &self,
            client_id: &str,
            lease_id: &str,
            request: &chatspeed_contracts::RuntimeShutdownRequest,
        ) -> Result<
            (
                chatspeed_contracts::RuntimeShutdownAcceptedDto,
                crate::lifecycle::ShutdownHandoff,
            ),
            RuntimeShutdownError,
        >;
    }

    /// Options for starting the control plane as the standalone runtime.
    pub struct RuntimeControlPlaneOptions {
        /// Directory that receives this instance's discovery document.
        pub discovery_dir: std::path::PathBuf,
        /// Lease lifecycle the runtime owns.
        pub leases: Arc<dyn RuntimeControlPlane>,
        /// Runtime-owned chat/model executor.
        ///
        /// `None` keeps the server desktop-like and makes every chat/model route
        /// answer a structured `runtime_unavailable` instead of pretending to run
        /// a turn.
        pub chat:
            Option<Arc<dyn crate::workflow::react::client::http::chat_commands::RuntimeChatPlane>>,
        /// Runtime-owned interactive terminal plane.
        ///
        /// `None` makes every terminal route answer a structured
        /// `runtime_unavailable`; the runtime always supplies the manager it
        /// assembled, so the routes are mounted but fail closed without an owner.
        pub terminal: Option<
            Arc<dyn crate::workflow::react::client::http::terminal_commands::RuntimeTerminalPlane>,
        >,
        /// Runtime-owned single-slot desktop Web MCP provider lifecycle (AC-8).
        ///
        /// `None` keeps the provider routes unmounted; the runtime always
        /// supplies the plane it assembled, so a provider can only be registered
        /// against a proven live lease.
        pub web_provider: Option<
            Arc<dyn crate::workflow::react::client::http::web_mcp_commands::RuntimeWebMcpPlane>,
        >,
    }
}

#[cfg(not(feature = "desktop"))]
pub use runtime_extension::{
    RuntimeControlPlane, RuntimeControlPlaneOptions, RuntimeLeaseError, RuntimeShutdownError,
};

#[cfg(not(feature = "desktop"))]
pub use crate::workflow::react::client::http::web_mcp_commands::{
    RuntimeWebMcpPlane, WebProviderLeaseCheck,
};

#[cfg(not(feature = "desktop"))]
pub use crate::workflow::react::client::http::chat_commands::{ChatStreamBroker, RuntimeChatPlane};

#[cfg(not(feature = "desktop"))]
pub use crate::workflow::react::client::http::terminal_commands::RuntimeTerminalPlane;

/// Shared router state.
#[derive(Clone)]
pub struct ControlPlaneState {
    pub svc: Arc<WorkflowApplicationService>,
    pub token: Arc<String>,
    pub server_instance_id: Arc<String>,
    pub(crate) idempotency: Arc<IdempotencyTracker>,
    /// Present only when this process is the standalone runtime owner.
    #[cfg(not(feature = "desktop"))]
    pub(crate) runtime: Option<Arc<dyn RuntimeControlPlane>>,
    /// Present only when this process owns the runtime chat executor.
    #[cfg(not(feature = "desktop"))]
    pub(crate) chat: Option<Arc<dyn RuntimeChatPlane>>,
    /// Present only when this process owns the runtime interactive terminal.
    #[cfg(not(feature = "desktop"))]
    pub(crate) terminal: Option<Arc<dyn RuntimeTerminalPlane>>,
    /// Per-chat SSE fan-out owned by this process.
    #[cfg(not(feature = "desktop"))]
    pub(crate) chat_streams: Arc<ChatStreamBroker>,
    /// Compatibility registry retained for the legacy bridge module, but never
    /// mounted or swept in production.
    #[cfg(not(feature = "desktop"))]
    pub(crate) bridge: Arc<super::client_bridge::ClientBridgeRegistry>,
    /// The single-slot desktop Web MCP provider lifecycle (AC-8).
    ///
    /// Present only when this process owns a runtime lease lifecycle, because a
    /// provider can only be registered against a proven `tauri` lease.
    #[cfg(not(feature = "desktop"))]
    pub(crate) web_provider: Option<Arc<dyn super::web_mcp_commands::RuntimeWebMcpPlane>>,
    /// Broadcast that flips when the control plane is asked to stop.
    ///
    /// Every long-lived route that would otherwise outlive the server watches it:
    /// an open SSE stream must end on request so axum's graceful shutdown can
    /// complete instead of hanging on a stream that never finishes. It is
    /// read-only here; the server task owns the sender.
    pub(crate) shutdown: tokio::sync::watch::Receiver<bool>,
}

/// Stable refusal for a closed admission gate.
///
/// The runtime is quiescing: it refuses new work with a stable
/// `runtime_stopping` code so a client does not retry against this instance and
/// instead re-reads `/control/v1/runtime/status`.
pub(crate) fn runtime_stopping_response(denied: &crate::lifecycle::AdmissionDenied) -> Response {
    dto::error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        denied.code,
        denied.message.clone(),
    )
}

/// Stable `runtime_stopping` refusal carrying an already-localized diagnostic.
///
/// Used by the non-HTTP canonical layers (e.g. the lease registry) that refuse a
/// closed gate without an [`crate::lifecycle::AdmissionDenied`] value in hand.
pub(crate) fn runtime_stopping_message_response(message: String) -> Response {
    dto::error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        chatspeed_contracts::RUNTIME_CODE_RUNTIME_STOPPING,
        message,
    )
}

impl ControlPlaneState {
    /// Fences one canonical work start/resume through the installed gate.
    ///
    /// Handler-level rather than middleware: a read route never takes an
    /// admission, and a long work item holds the returned ticket for its whole
    /// lifetime without holding any gate lock.
    pub(crate) fn admit_work(
        &self,
        kind: crate::lifecycle::WorkKind,
    ) -> Result<crate::lifecycle::AdmissionTicket, HandlerRefusal> {
        self.svc
            .admit_work(kind)
            .map_err(|denied| HandlerRefusal::new(runtime_stopping_response(&denied)))
    }
}

/// A handler refusal carried by value.
///
/// The stable refusal is a whole `Response`, which is large; returning it
/// directly as a `Result` error would inflate every `Result` in the handler path
/// (`clippy::result_large_err`), so it is boxed and unwrapped only when the
/// response is actually returned to the client.
pub(crate) struct HandlerRefusal(Box<Response>);

impl HandlerRefusal {
    pub(crate) fn new(response: Response) -> Self {
        Self(Box::new(response))
    }

    /// Unwraps into the response to send to the client.
    pub(crate) fn into_response(self) -> Response {
        *self.0
    }
}

/// Handle for a running control-plane server.
#[derive(Clone)]
pub struct ControlPlaneHandle {
    pub port: u16,
    pub server_instance_id: String,
    shutdown: tokio::sync::watch::Sender<bool>,
    /// Flips to `true` once the listener, the SSE streams and the owner-fenced
    /// discovery cleanup have all finished.
    #[cfg(not(feature = "desktop"))]
    finished: tokio::sync::watch::Receiver<bool>,
}

/// The active control-plane handle, retained so the desktop app can request a
/// graceful shutdown (which also removes this instance's discovery document).
static ACTIVE_HANDLE: std::sync::Mutex<Option<ControlPlaneHandle>> = std::sync::Mutex::new(None);

/// Requests graceful shutdown of the active control plane, if any.
pub fn request_shutdown() {
    if let Some(handle) = ACTIVE_HANDLE.lock().unwrap().take() {
        handle.shutdown();
    }
}

impl ControlPlaneHandle {
    /// Requests a graceful shutdown and removes the discovery document when it
    /// still belongs to this instance.
    pub fn shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    /// Waits until the server has fully stopped and removed its own discovery
    /// document.
    ///
    /// The runtime holds its runtime-directory lock across this await, so the
    /// lock is only released after the canonical HTTP server is truly gone.
    #[cfg(not(feature = "desktop"))]
    pub async fn wait(&self) {
        let mut finished = self.finished.clone();
        while !*finished.borrow() {
            if finished.changed().await.is_err() {
                return;
            }
        }
    }
}

fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn now_timestamp() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();
    format!("unix-{}", seconds)
}

/// Starts the control plane on an ephemeral loopback port and publishes the
/// discovery document under the default runtime directory.
pub async fn start(svc: Arc<WorkflowApplicationService>) -> Result<ControlPlaneHandle, String> {
    start_with_discovery_dir(svc, None).await
}

/// Starts the control plane and publishes its discovery document in an
/// explicit runtime directory.
///
/// The standalone runtime passes its own `<runtime-dir>` so a runtime instance
/// and a desktop instance on the same machine publish independent endpoints and
/// tokens (AC-1/AC-6). Passing `None` keeps the desktop default
/// (`${CHATSPEED_HOME:-~/.chatspeed}/runtime`).
pub async fn start_with_discovery_dir(
    svc: Arc<WorkflowApplicationService>,
    discovery_dir: Option<std::path::PathBuf>,
) -> Result<ControlPlaneHandle, String> {
    #[cfg(feature = "desktop")]
    {
        start_inner(svc, discovery_dir).await
    }
    #[cfg(not(feature = "desktop"))]
    {
        start_inner(svc, discovery_dir, None, None, None, None).await
    }
}

/// Starts the control plane as the standalone runtime.
///
/// This is the single canonical server: it serves the same workflow,
/// capability, automation and SSE routes, reports the runtime's service
/// identity on `/meta`, and adds the bearer-protected client-lease lifecycle
/// (`register`/`renew`/`release`). The runtime keeps its own runtime-directory
/// lock and awaits [`ControlPlaneHandle::wait`] before releasing it.
#[cfg(not(feature = "desktop"))]
pub async fn start_runtime_control_plane(
    svc: Arc<WorkflowApplicationService>,
    options: RuntimeControlPlaneOptions,
) -> Result<ControlPlaneHandle, String> {
    start_inner(
        svc,
        Some(options.discovery_dir),
        Some(options.leases),
        options.chat,
        options.terminal,
        options.web_provider,
    )
    .await
}

async fn start_inner(
    svc: Arc<WorkflowApplicationService>,
    discovery_dir: Option<std::path::PathBuf>,
    #[cfg(not(feature = "desktop"))] runtime: Option<Arc<dyn RuntimeControlPlane>>,
    #[cfg(not(feature = "desktop"))] chat: Option<Arc<dyn RuntimeChatPlane>>,
    #[cfg(not(feature = "desktop"))] terminal: Option<Arc<dyn RuntimeTerminalPlane>>,
    #[cfg(not(feature = "desktop"))] web_provider: Option<Arc<dyn RuntimeWebMcpPlane>>,
) -> Result<ControlPlaneHandle, String> {
    let token = Arc::new(generate_token());
    let server_instance_id = Arc::new(svc.gateway.broker().server_instance_id().to_string());

    // Retain the registry for legacy module compatibility. It is not mounted
    // into the production router and is not part of the runtime sweeper.
    #[cfg(not(feature = "desktop"))]
    let bridge = svc.bridge_registry();

    // The shutdown broadcast every observer (including open SSE streams) watches.
    // Created before the router state so a stream can end the instant the server
    // is asked to stop, which is what lets graceful shutdown complete instead of
    // hanging on a never-ending event stream.
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);

    let state = ControlPlaneState {
        svc,
        token: token.clone(),
        server_instance_id: server_instance_id.clone(),
        idempotency: Arc::new(IdempotencyTracker::new(IDEMPOTENCY_CACHE_SIZE)),
        #[cfg(not(feature = "desktop"))]
        runtime,
        #[cfg(not(feature = "desktop"))]
        chat,
        #[cfg(not(feature = "desktop"))]
        terminal,
        #[cfg(not(feature = "desktop"))]
        chat_streams: Arc::new(ChatStreamBroker::new()),
        #[cfg(not(feature = "desktop"))]
        bridge,
        #[cfg(not(feature = "desktop"))]
        web_provider,
        shutdown: shutdown_rx.clone(),
    };

    // The runtime sweeper owns terminal and provider lease cleanup. The legacy
    // bridge registry is not part of the production lifecycle.
    #[cfg(not(feature = "desktop"))]
    let (terminal_for_sweeper, runtime_for_sweeper, provider_for_sweeper) = (
        state.terminal.clone(),
        state.runtime.clone(),
        state.web_provider.clone(),
    );

    let router = build_router(state);

    let listener = tokio::net::TcpListener::bind((CONTROL_PLANE_HOST, 0))
        .await
        .map_err(|e| format!("failed to bind control plane listener: {}", e))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();

    let discovery_document = ControlPlaneDiscovery {
        protocol_version: CONTROL_PROTOCOL_VERSION.to_string(),
        server_instance_id: (*server_instance_id).clone(),
        pid: std::process::id(),
        host: CONTROL_PLANE_HOST.to_string(),
        port,
        token: (*token).clone(),
        started_at: now_timestamp(),
    };
    let publish_dir = discovery_dir
        .clone()
        .unwrap_or_else(discovery::discovery_dir);
    let publish_path = discovery::discovery_path_in(&publish_dir);
    discovery::write_discovery_in(&publish_dir, &discovery_document)?;
    log::info!(
        "[ControlPlane] Published discovery document at {}",
        publish_path.display()
    );

    #[cfg(not(feature = "desktop"))]
    spawn_runtime_sweeper(
        terminal_for_sweeper,
        runtime_for_sweeper,
        provider_for_sweeper,
        shutdown_tx.subscribe(),
    );
    // Only a runtime owner needs to await full shutdown; the desktop app
    // requests shutdown and exits.
    #[cfg(not(feature = "desktop"))]
    let (finished_tx, finished_rx) = tokio::sync::watch::channel(false);
    let cleanup_instance_id = (*server_instance_id).clone();
    let cleanup_dir = publish_dir.clone();
    tokio::spawn(async move {
        let server = axum::serve(listener, router).with_graceful_shutdown(async move {
            let _ = shutdown_rx.changed().await;
            log::info!("[ControlPlane] Shutdown signal received");
        });
        if let Err(error) = server.await {
            log::warn!("[ControlPlane] Server terminated with error: {}", error);
        }
        discovery::remove_discovery_if_instance_in(&cleanup_dir, &cleanup_instance_id);
        #[cfg(not(feature = "desktop"))]
        let _ = finished_tx.send_replace(true);
        log::info!("[ControlPlane] Server stopped");
    });

    log::info!(
        "[ControlPlane] Listening on {}:{} (instance {}, pid {})",
        CONTROL_PLANE_HOST,
        port,
        server_instance_id,
        std::process::id()
    );

    let handle = ControlPlaneHandle {
        port,
        server_instance_id: (*server_instance_id).clone(),
        shutdown: shutdown_tx,
        #[cfg(not(feature = "desktop"))]
        finished: finished_rx,
    };
    *ACTIVE_HANDLE.lock().unwrap() = Some(handle.clone());
    Ok(handle)
}

// (Token material is only cloned into the discovery document and the router
// state; it never enters log paths.)

/// Interval between runtime lease/expiry sweeps.
#[cfg(not(feature = "desktop"))]
const RUNTIME_SWEEP_INTERVAL: Duration = Duration::from_secs(5);

/// Periodically drops bridge and terminal sessions whose lease is gone or whose
/// session TTL elapsed.
///
/// Without this, a pending bridge invocation for a client that lost its lease
/// (or vanished without unregistering) would only fail when its own deadline
/// elapsed, and a user terminal started by a released lease would keep its PTY
/// running forever. Both checks resolve the live lease through the same runtime
/// authority the routes use.
#[cfg(not(feature = "desktop"))]
fn spawn_runtime_sweeper(
    terminal: Option<Arc<dyn RuntimeTerminalPlane>>,
    runtime: Option<Arc<dyn RuntimeControlPlane>>,
    web_provider: Option<Arc<dyn RuntimeWebMcpPlane>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let Some(runtime) = runtime else {
        return;
    };
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(RUNTIME_SWEEP_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let is_valid =
                        |client_id: &str, lease_id: &str| runtime.validate_lease(client_id, lease_id).is_ok();
                    // Terminal sessions are bound to the registering lease, so a
                    // released or expired lease tears them down here.
                    if let Some(terminal) = terminal.as_ref() {
                        terminal.sweep_invalid_leases(&is_valid);
                    }
                    // The desktop Web MCP provider is bound to its registering
                    // lease, so a released or expired lease drops the slot here
                    // instead of leaving the runtime dialing a dead provider.
                    if let Some(provider) = web_provider.as_ref() {
                        let check = ClosureLeaseCheck(&is_valid);
                        provider.sweep_invalid_leases(&check).await;
                    }
                }
                _ = shutdown.changed() => return,
            }
        }
    });
}

/// Adapter turning a plain lease-validity closure into the [`WebProviderLeaseCheck`]
/// the provider sweep consumes.
#[cfg(not(feature = "desktop"))]
struct ClosureLeaseCheck<'a>(&'a (dyn Fn(&str, &str) -> bool + Send + Sync));

#[cfg(not(feature = "desktop"))]
impl WebProviderLeaseCheck for ClosureLeaseCheck<'_> {
    fn is_valid(&self, client_id: &str, lease_id: &str) -> bool {
        (self.0)(client_id, lease_id)
    }
}

#[cfg(all(test, not(feature = "desktop")))]
fn add_legacy_bridge_routes(router: Router<ControlPlaneState>) -> Router<ControlPlaneState> {
    router
        .merge(super::client_bridge::client_bridge_router())
        .route(
            "/control/v1/client-capabilities/{capability}/invoke",
            post(invoke_client_capability),
        )
}

#[cfg(any(not(test), feature = "desktop"))]
fn add_legacy_bridge_routes(router: Router<ControlPlaneState>) -> Router<ControlPlaneState> {
    router
}

fn build_router(state: ControlPlaneState) -> Router {
    let router =
        Router::new()
            .route("/control/v1/meta", get(meta))
            // Agent reads and the canonical agent mutations. The collection POST
            // creates; the item PUT/PATCH updates and DELETE removes. The POST
            // `/update` and `/delete` aliases exist because the desktop's runtime
            // client is deliberately POST-only (it exposes no PUT/DELETE verb), so
            // the desktop adapter reaches the exact same typed handler as any other
            // client instead of a second code path. Mutations require the bearer
            // token and an `Idempotency-Key`.
            .route("/control/v1/agents", get(list_agents).post(add_agent))
            .route(
                "/control/v1/agents/{agent_id}",
                get(get_agent)
                    .put(update_agent)
                    .patch(update_agent)
                    .delete(delete_agent),
            )
            .route("/control/v1/agents/{agent_id}/update", post(update_agent))
            .route("/control/v1/agents/{agent_id}/delete", post(delete_agent))
            .route(
                "/control/v1/workflows",
                get(list_workflows).post(create_workflow).layer(
                    axum::extract::DefaultBodyLimit::max(LARGE_PAYLOAD_BODY_BYTES),
                ),
            )
            .route("/control/v1/workflows/{session_id}", get(get_workflow))
            .route(
                "/control/v1/workflows/{session_id}/start",
                post(start_workflow).layer(axum::extract::DefaultBodyLimit::max(
                    LARGE_PAYLOAD_BODY_BYTES,
                )),
            )
            .route(
                "/control/v1/workflows/{session_id}/signal",
                post(signal_workflow).layer(axum::extract::DefaultBodyLimit::max(
                    LARGE_PAYLOAD_BODY_BYTES,
                )),
            )
            .route(
                "/control/v1/workflows/{session_id}/stop",
                post(stop_workflow),
            )
            .route(
                "/control/v1/workflows/{session_id}/events",
                get(list_events),
            )
            .route(
                "/control/v1/workflows/{session_id}/stream",
                get(sse::stream_workflow_events),
            )
            // Phase 3 capability read surface. Additive and read-only: the Agent
            // Skill and MCP inventory/doctor facts are exposed from the same
            // CapabilityApplicationService the Tauri adapters use, so the CLI and
            // the desktop can never disagree about them (AC-1/AC-11).
            //
            // The workflow/data compatibility command routers carry a single large
            // payload route family (`add_workflow_message`, `add_message` with an
            // image DataURL), so they get the large-payload limit. It is applied to
            // the sub-router before the merge; the outer default still wraps the
            // route, but this inner layer runs later and therefore wins for these
            // routes only.
            .merge(
                crate::workflow::react::client::http::workflow_commands::workflow_command_router()
                    .layer(axum::extract::DefaultBodyLimit::max(
                        LARGE_PAYLOAD_BODY_BYTES,
                    )),
            )
            .merge(
                crate::workflow::react::client::http::data_commands::data_command_router().layer(
                    axum::extract::DefaultBodyLimit::max(LARGE_PAYLOAD_BODY_BYTES),
                ),
            )
            .route("/control/v1/skill-targets", get(list_skill_targets))
            .route("/control/v1/skills", get(list_capability_skills))
            .route("/control/v1/mcp-servers", get(list_capability_mcp_servers))
            .route(
                "/control/v1/capability-operations/{operation_id}",
                get(get_capability_operation),
            )
            .route("/control/v1/capability-doctor", get(get_capability_doctor))
            .route(
                "/control/v1/capability-doctor/reconcile",
                post(reconcile_capability),
            )
            // Fixed desktop Web MCP provider lifecycle. The provider is the only
            // production web execution path: it is registered with the runtime and
            // reached through the canonical MCP client/tool registry. The legacy
            // client-pull bridge is intentionally not mounted here; its types and
            // unit tests remain as migration material, but no production request can
            // enqueue web work through it.
            .route(CLIENT_CAPABILITIES_PATH, get(list_client_capabilities))
            // Phase 3 capability mutations. These are the only Skill mutation
            // routes: each one delegates to the same CapabilityApplicationService
            // the Tauri commands use, so the CLI cannot reach a second installer
            // (AC-1).
            .route("/control/v1/skill-check", post(check_capability_skill))
            .route("/control/v1/skill-install", post(install_capability_skill))
            .route(
                "/control/v1/skill-uninstall",
                post(uninstall_capability_skill),
            )
            // Phase 3 MCP mutations and bounded reads. Same rule as the Skill routes:
            // one facade, no second mutation path (AC-1/AC-9..AC-12).
            .route("/control/v1/mcp-install", post(install_capability_mcp))
            .route("/control/v1/mcp-uninstall", post(uninstall_capability_mcp))
            .route("/control/v1/mcp-enable", post(enable_capability_mcp))
            .route("/control/v1/mcp-disable", post(disable_capability_mcp))
            .route("/control/v1/mcp-restart", post(restart_capability_mcp))
            .route("/control/v1/mcp-refresh", post(refresh_capability_mcp))
            .route("/control/v1/mcp-tools", get(get_capability_mcp_tools))
            .route("/control/v1/mcp-status", get(get_capability_mcp_status))
            // Phase 3 MCP compatibility reads/mutations. The desktop MCP page keeps
            // its legacy config-shaped command wire (editable records, a single
            // record, a whole-config update, typed tool declarations, one tool's
            // enable/disable), which the descriptor routes above do not cover. Each
            // handler delegates to the same `CapabilityApplicationService` and the
            // same idempotency journal as every other route, so there is never a
            // second installer or a second read path (AC-1/AC-11).
            .route("/control/v1/mcp-records", get(list_capability_mcp_records))
            .route("/control/v1/mcp-record", get(get_capability_mcp_record))
            .route("/control/v1/mcp-update", post(update_capability_mcp))
            .route(
                "/control/v1/mcp-tool-declarations",
                get(get_capability_mcp_tool_declarations),
            )
            .route(
                "/control/v1/mcp-tool-status",
                post(set_capability_mcp_tool_status),
            )
            // Manual tool invocation. Deliberately non-durable: it opens no journal
            // and needs no `Idempotency-Key`, and it returns the exact MCP result so
            // the caller sees what the server produced (AC-11).
            .route("/control/v1/mcp-call", post(call_capability_mcp_tool))
            // Phase 3D local automation surface. Additive: every route resolves to
            // the same `AutomationApplicationService` the Tauri commands and the
            // scheduler use, so HTTP, the `cs` CLI and the desktop can never
            // disagree about validation, revision, idempotency or run status
            // (AC-1/AC-9/INV-2). Mutations are bearer + idempotency-key required.
            .route(
                "/control/v1/automations",
                get(list_automations).post(create_automation),
            )
            .route("/control/v1/automation-draft", post(draft_automation))
            .route("/control/v1/automation-apply", post(apply_automation))
            .route(
                "/control/v1/automations/{automation_id}",
                get(get_automation),
            )
            .route(
                "/control/v1/automations/{automation_id}/runs",
                get(list_automation_runs),
            )
            .route(
                "/control/v1/automations/{automation_id}/update",
                post(update_automation),
            )
            .route(
                "/control/v1/automations/{automation_id}/enable",
                post(enable_automation),
            )
            .route(
                "/control/v1/automations/{automation_id}/disable",
                post(disable_automation),
            )
            .route(
                "/control/v1/automations/{automation_id}/run",
                post(run_automation),
            )
            .route(
                "/control/v1/automations/{automation_id}/delete",
                post(delete_automation),
            );

    // Runtime-only plugin management. The static `agent-skills` bundle is owned
    // by the runtime's `PluginService`; the desktop and every other client reach
    // it only through these fixed typed routes, which never accept a path, a
    // shell string or a generic command envelope. Mutations are bearer +
    // idempotency-key required and take only an empty body. The service sits
    // behind the runtime-only `plugin-service` feature, so the desktop build
    // never mounts these routes; a workspace-wide build still compiles the
    // lifecycle, because the backend enables the feature by default.
    #[cfg(feature = "plugin-service")]
    let router = router
        .route(
            "/control/v1/plugins/agent-skills",
            get(get_agent_skills_plugin),
        )
        .route(
            "/control/v1/plugins/agent-skills/load",
            post(load_agent_skills_plugin),
        )
        .route(
            "/control/v1/plugins/{plugin_id}/ui/{*asset_path}",
            get(get_plugin_ui_asset),
        )
        .route(
            "/control/v1/plugins/agent-skills/disable",
            post(disable_agent_skills_plugin),
        )
        .route(
            "/control/v1/plugins/agent-skills/uninstall",
            post(uninstall_agent_skills_plugin),
        );

    // The standalone runtime owns the client-lease lifecycle, so those routes
    // exist only when a runtime extension is present. They are added before the
    // auth layer so they are bearer-protected and body-limited like every other
    // mutation; the desktop server never mounts them.
    #[cfg(not(feature = "desktop"))]
    let router = if state.runtime.is_some() {
        router
            .route("/control/v1/clients/register", post(register_client))
            .route("/control/v1/clients/{client_id}/renew", post(renew_client))
            .route(
                "/control/v1/clients/{client_id}/release",
                post(release_client),
            )
            // Increment-only runtime lifecycle surface (U-4). The status read is
            // bearer-protected; the shutdown route additionally proves a live
            // lease, the expected instance id, an explicit confirmation and a
            // mandatory Idempotency-Key, and answers 202 Accepted (never a
            // completion claim).
            .route("/control/v1/runtime/status", get(runtime_status))
            .route("/control/v1/runtime/shutdown", post(runtime_shutdown))
            .merge(add_legacy_bridge_routes(Router::new()))
            // The desktop Web MCP provider lifecycle is mounted under the same
            // bearer middleware: every call must additionally prove a live
            // `tauri` lease, so the bearer token alone cannot install a provider.
            .merge(super::web_mcp_commands::web_mcp_router())
    } else {
        router
    };

    // The runtime chat/model surface is mounted unconditionally in the
    // desktop-free build: a process without a chat owner answers a structured
    // `runtime_unavailable` rather than publishing a route that silently lies.
    // It is merged before the auth/body-limit layers like every other route.
    #[cfg(not(feature = "desktop"))]
    let router = router.merge(crate::workflow::react::client::http::chat_commands::chat_router());

    // The runtime interactive terminal surface follows the same rule: it is
    // mounted in the desktop-free build and fails closed with
    // `runtime_unavailable` when the process owns no terminal plane. Every
    // terminal route additionally proves a live client lease, so the bearer
    // token alone can never drive a user's shell.
    #[cfg(not(feature = "desktop"))]
    let router =
        router.merge(crate::workflow::react::client::http::terminal_commands::terminal_router());

    router
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_bearer,
        ))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

#[cfg(feature = "desktop")]
async fn meta(State(state): State<ControlPlaneState>) -> Json<MetaResponse> {
    Json(MetaResponse {
        service: DESKTOP_SERVICE_NAME.to_string(),
        protocol_version: dto::PROTOCOL_VERSION.to_string(),
        schema_version: crate::workflow::react::client::hub::STREAM_SCHEMA_VERSION,
        server_instance_id: (*state.server_instance_id).clone(),
        pid: std::process::id(),
        package_version: None,
    })
}

#[cfg(not(feature = "desktop"))]
async fn meta(State(state): State<ControlPlaneState>) -> Json<MetaResponse> {
    let service = state
        .runtime
        .as_ref()
        .map(|runtime| runtime.service_name().to_string())
        .unwrap_or_else(|| DESKTOP_SERVICE_NAME.to_string());
    Json(MetaResponse {
        service,
        protocol_version: dto::PROTOCOL_VERSION.to_string(),
        schema_version: crate::workflow::react::client::hub::STREAM_SCHEMA_VERSION,
        server_instance_id: (*state.server_instance_id).clone(),
        pid: std::process::id(),
        package_version: state
            .runtime
            .as_ref()
            .map(|_| env!("CARGO_PKG_VERSION").to_string()),
    })
}

/// Lease routes are only mounted for a runtime owner; every handler still fails
/// closed if the extension is somehow absent.
#[cfg(not(feature = "desktop"))]
fn runtime_missing_response() -> Response {
    dto::error_response(
        StatusCode::NOT_FOUND,
        "not_found",
        "This control plane does not own a client lease lifecycle".to_string(),
    )
}

#[cfg(not(feature = "desktop"))]
fn runtime_lease_error_response(error: &RuntimeLeaseError) -> Response {
    match error {
        RuntimeLeaseError::InvalidInput(message) => {
            dto::error_response(StatusCode::BAD_REQUEST, "invalid_input", message.clone())
        }
        RuntimeLeaseError::NotFound(client_id) => dto::error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("No active lease for client `{client_id}`"),
        ),
        RuntimeLeaseError::Stopping(message) => runtime_stopping_message_response(message.clone()),
    }
}

#[cfg(not(feature = "desktop"))]
async fn register_client(State(state): State<ControlPlaneState>, body: String) -> Response {
    let Some(runtime) = state.runtime.as_ref() else {
        return runtime_missing_response();
    };
    // Registering a lease is runtime work, but the fence lives at the lowest
    // canonical layer (the lease registry itself), so a direct, non-HTTP caller
    // is refused on the same gate. This handler is a pure transport adapter.
    let request: ClientLeaseRequest = match serde_json::from_str(&body) {
        Ok(request) => request,
        Err(_) => {
            return dto::error_response(
                StatusCode::BAD_REQUEST,
                "invalid_input",
                "Malformed JSON lease request".to_string(),
            )
        }
    };
    match runtime.register_lease(&request) {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(error) => runtime_lease_error_response(&error),
    }
}

#[cfg(not(feature = "desktop"))]
async fn renew_client(
    State(state): State<ControlPlaneState>,
    Path(client_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(runtime) = state.runtime.as_ref() else {
        return runtime_missing_response();
    };
    let lease_id = match runtime_lease_proof(&headers) {
        Ok(lease_id) => lease_id,
        Err(refusal) => return refusal.into_response(),
    };
    match runtime.renew_lease(&client_id, &lease_id) {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(error) => runtime_lease_error_response(&error),
    }
}

#[cfg(not(feature = "desktop"))]
#[derive(Deserialize, Default)]
struct ReleaseLeaseQuery {
    #[serde(default)]
    shutdown_if_idle: bool,
}

#[cfg(not(feature = "desktop"))]
async fn release_client(
    State(state): State<ControlPlaneState>,
    Path(client_id): Path<String>,
    Query(query): Query<ReleaseLeaseQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(runtime) = state.runtime.as_ref() else {
        return runtime_missing_response();
    };
    let lease_id = match runtime_lease_proof(&headers) {
        Ok(lease_id) => lease_id,
        Err(refusal) => return refusal.into_response(),
    };
    if query.shutdown_if_idle {
        return match runtime.release_lease_for_desktop_exit(&client_id, &lease_id) {
            Ok(handoff) => {
                let response = (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "idle_shutdown": handoff.is_some()
                    })),
                )
                    .into_response();
                attach_shutdown_handoff(response, handoff).await
            }
            Err(error) => runtime_lease_error_response(&error),
        };
    }
    match runtime.release_lease(&client_id, &lease_id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => runtime_lease_error_response(&error),
    }
}

/// `GET /control/v1/runtime/status` — the authoritative lifecycle status.
#[cfg(not(feature = "desktop"))]
async fn runtime_status(State(state): State<ControlPlaneState>) -> Response {
    let Some(runtime) = state.runtime.as_ref() else {
        return runtime_missing_response();
    };
    Json(runtime.runtime_status()).into_response()
}

/// Reads the shutdown lease proof from dedicated headers.
///
/// The proof travels in the [`RUNTIME_CLIENT_HEADER`] / [`RUNTIME_LEASE_HEADER`]
/// headers, never in the URL, query string or body, so it cannot leak into a log
/// line or a history entry.
#[cfg(not(feature = "desktop"))]
fn runtime_proof(headers: &HeaderMap) -> Result<(String, String), HandlerRefusal> {
    let field = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                HandlerRefusal::new(dto::error_response(
                    StatusCode::FORBIDDEN,
                    RUNTIME_CODE_LEASE_INVALID,
                    format!("missing required runtime proof header `{name}`"),
                ))
            })
    };
    Ok((field(RUNTIME_CLIENT_HEADER)?, field(RUNTIME_LEASE_HEADER)?))
}

#[cfg(not(feature = "desktop"))]
fn runtime_lease_proof(headers: &HeaderMap) -> Result<String, HandlerRefusal> {
    headers
        .get(RUNTIME_LEASE_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            HandlerRefusal::new(dto::error_response(
                StatusCode::FORBIDDEN,
                RUNTIME_CODE_LEASE_INVALID,
                "Missing runtime lease proof".to_string(),
            ))
        })
}

/// Maps a coordinated-shutdown refusal to a stable status and code.
#[cfg(not(feature = "desktop"))]
fn runtime_shutdown_error_response(error: &RuntimeShutdownError, service: &str) -> Response {
    match error {
        RuntimeShutdownError::InstanceMismatch { expected, actual } => dto::error_response(
            StatusCode::CONFLICT,
            RUNTIME_CODE_INSTANCE_MISMATCH,
            format!("expected instance `{expected}` but the live instance is `{actual}`"),
        ),
        RuntimeShutdownError::NotConfirmed => dto::error_response(
            StatusCode::BAD_REQUEST,
            RUNTIME_CODE_NOT_CONFIRMED,
            "the runtime shutdown request must set confirm to true".to_string(),
        ),
        RuntimeShutdownError::LeaseInvalid(client_id) => dto::error_response(
            StatusCode::FORBIDDEN,
            RUNTIME_CODE_LEASE_INVALID,
            format!("no live lease for client `{client_id}`"),
        ),
        RuntimeShutdownError::AlreadyStopping => dto::error_response(
            StatusCode::CONFLICT,
            chatspeed_contracts::RUNTIME_CODE_ALREADY_STOPPING,
            format!("{service} is already shutting down"),
        ),
    }
}

/// `POST /control/v1/runtime/shutdown` — requests a coordinated shutdown.
///
/// The gate is closed synchronously and the accepted operation is answered with
/// `202 Accepted`. The [`crate::lifecycle::ShutdownHandoff`] is attached to the
/// response *body* stream, so the shutdown worker is released only once the
/// caller has consumed or dropped that body — never on handler return. The
/// handler never awaits this runtime's own server shutdown, so there is no
/// self-deadlock.
#[cfg(not(feature = "desktop"))]
async fn runtime_shutdown(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let Some(runtime) = state.runtime.clone() else {
        return runtime_missing_response();
    };
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("runtime:shutdown");
    }
    let (client_id, lease_id) = match runtime_proof(&headers) {
        Ok(proof) => proof,
        Err(refusal) => return refusal.into_response(),
    };

    // Validate the proof *before* the idempotency cache: a replayed `202` must
    // still be backed by a currently valid instance, confirmation and lease, so
    // a released or expired lease can never replay an old acceptance.
    let request: RuntimeShutdownRequest = match serde_json::from_str(&body) {
        Ok(request) => request,
        Err(error) => {
            return dto::error_response(
                StatusCode::BAD_REQUEST,
                "invalid_input",
                format!("Invalid runtime shutdown request: {error}"),
            );
        }
    };
    let service = runtime.service_name().to_string();
    if let Err(error) = runtime.validate_shutdown_proof(&client_id, &lease_id, &request) {
        return runtime_shutdown_error_response(&error, &service);
    }

    // The hand-off produced by the accepted request, taken by the final response
    // wrapper below. A replayed key runs the closure zero times, so the slot
    // stays empty and the original worker keeps running (released exactly once).
    let handoff_slot: Arc<std::sync::Mutex<Option<crate::lifecycle::ShutdownHandoff>>> =
        Arc::new(std::sync::Mutex::new(None));
    let slot = handoff_slot.clone();
    let response = with_idempotency(&state, &headers, &body, move |_state, body| async move {
        let request: RuntimeShutdownRequest = match serde_json::from_str(&body) {
            Ok(request) => request,
            Err(error) => {
                return dto::error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_input",
                    format!("Invalid runtime shutdown request: {error}"),
                );
            }
        };
        match runtime.request_shutdown(&client_id, &lease_id, &request) {
            Ok((accepted, handoff)) => {
                *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handoff);
                (StatusCode::ACCEPTED, Json(accepted)).into_response()
            }
            Err(error) => runtime_shutdown_error_response(&error, &service),
        }
    })
    .await;

    // The idempotency layer has already captured the buffered response as bytes;
    // wrap the final (possibly replayed) outer body so the worker is released on
    // body completion or drop, never on handler return.
    let handoff = handoff_slot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    attach_shutdown_handoff(response, handoff).await
}

/// Bounded read for the buffered shutdown acceptance body.
#[cfg(not(feature = "desktop"))]
const SHUTDOWN_BODY_BYTES: usize = 64 * 1024;

/// Wraps an accepted shutdown response so the [`crate::lifecycle::ShutdownHandoff`]
/// is owned by the response body stream.
///
/// The first poll yields the entire JSON body; the end of the body (or a drop of
/// the stream) releases the worker exactly once. When no hand-off was produced
/// (a replayed or refused response) the response is returned untouched.
#[cfg(not(feature = "desktop"))]
async fn attach_shutdown_handoff(
    response: Response,
    handoff: Option<crate::lifecycle::ShutdownHandoff>,
) -> Response {
    let Some(handoff) = handoff else {
        return response;
    };
    let (parts, body) = response.into_parts();
    let bytes = match axum::body::to_bytes(body, SHUTDOWN_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            // The buffered body was unreadable; release the worker immediately
            // rather than stranding it behind a body nobody can consume.
            drop(handoff);
            return Response::from_parts(parts, axum::body::Body::empty());
        }
    };
    let stream = ShutdownBodyStream {
        bytes: Some(bytes),
        handoff: Some(handoff),
    };
    Response::builder()
        .status(parts.status)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from_stream(stream))
        .unwrap_or_else(|_| {
            dto::error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Failed to build the shutdown response".to_string(),
            )
        })
}

/// Response body stream that owns the shutdown hand-off.
///
/// The first poll returns the whole body; the following poll (EOF) drops the
/// hand-off and releases the worker. Dropping the stream early also releases it,
/// so a client that disconnects still lets the exit proceed.
#[cfg(not(feature = "desktop"))]
struct ShutdownBodyStream {
    bytes: Option<axum::body::Bytes>,
    handoff: Option<crate::lifecycle::ShutdownHandoff>,
}

#[cfg(not(feature = "desktop"))]
impl futures_util::Stream for ShutdownBodyStream {
    type Item = Result<axum::body::Bytes, std::io::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        if let Some(bytes) = self.bytes.take() {
            return std::task::Poll::Ready(Some(Ok(bytes)));
        }
        // EOF: release the worker exactly once, then end the body.
        self.handoff.take();
        std::task::Poll::Ready(None)
    }
}

async fn list_agents(State(state): State<ControlPlaneState>) -> Response {
    match state.svc.agent_list().await {
        // `Agent` is already snake_case at the top level while its nested model
        // configs are camelCase, so it is serialized as-is: the recursive
        // `snake_json_response` re-casing would corrupt `models` for the
        // desktop adapter that decodes the response back into `Agent`.
        Ok(agents) => Json(agents).into_response(),
        Err(error) => dto::application_error_response(&error),
    }
}

async fn get_agent(
    State(state): State<ControlPlaneState>,
    Path(agent_id): Path<String>,
) -> Response {
    match state.svc.agent_get(&agent_id).await {
        Ok(Some(agent)) => Json(agent).into_response(),
        Ok(None) => dto::application_error_response(&ApplicationError::not_found(format!(
            "Agent {} not found",
            agent_id
        ))),
        Err(error) => dto::application_error_response(&error),
    }
}

/// `POST /control/v1/agents` — creates an agent. The runtime generates the
/// stable id and applies the canonical sanitize/validation rules in the
/// application service, so the desktop and any other client cannot create
/// divergent agents. Idempotency-required for retry safety.
async fn add_agent(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("agents:add");
    }
    with_idempotency(&state, &headers, &body, |state, body| async move {
        let agent: Agent = match parse_body_or_error(&body, "agent") {
            Ok(agent) => agent,
            Err(response) => return response,
        };
        match state.svc.agent_add(agent).await {
            Ok(id) => (StatusCode::CREATED, Json(serde_json::json!({ "id": id }))).into_response(),
            Err(error) => dto::application_error_response(&error),
        }
    })
    .await
}

/// `PUT`/`PATCH /control/v1/agents/{agent_id}` (and the POST alias) — updates an
/// agent. The path id is authoritative for the target row.
async fn update_agent(
    State(state): State<ControlPlaneState>,
    Path(agent_id): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("agents:update");
    }
    with_idempotency(&state, &headers, &body, move |state, body| async move {
        let mut agent: Agent = match parse_body_or_error(&body, "agent") {
            Ok(agent) => agent,
            Err(response) => return response,
        };
        // The path parameter is authoritative for the target agent.
        agent.id = agent_id.clone();
        match state.svc.agent_update(agent).await {
            Ok(()) => Json(serde_json::json!({ "id": agent_id })).into_response(),
            Err(error) => dto::application_error_response(&error),
        }
    })
    .await
}

/// `DELETE /control/v1/agents/{agent_id}` (and the POST alias) — deletes an
/// agent. System agents are refused by the application service.
async fn delete_agent(
    State(state): State<ControlPlaneState>,
    Path(agent_id): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("agents:delete");
    }
    with_idempotency(&state, &headers, &body, move |state, _body| async move {
        match state.svc.agent_delete(&agent_id).await {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => dto::application_error_response(&error),
        }
    })
    .await
}

async fn list_workflows(State(state): State<ControlPlaneState>) -> Response {
    match state.svc.workflow_list().await {
        Ok(workflows) => snake_json_response(serde_json::to_value(&workflows)),
        Err(error) => dto::application_error_response(&error),
    }
}

async fn create_workflow(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    with_idempotency(&state, &headers, &body, |state, body| async move {
        let request: WorkflowCreateRequest = match serde_json::from_str(&body) {
            Ok(request) => request,
            Err(error) => {
                return dto::error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_input",
                    format!("Invalid create request: {}", error),
                );
            }
        };
        match state.svc.create_workflow(request).await {
            Ok(session_id) => (
                StatusCode::CREATED,
                Json(serde_json::json!({ "session_id": session_id })),
            )
                .into_response(),
            Err(error) => dto::application_error_response(&error),
        }
    })
    .await
}

#[derive(serde::Deserialize)]
struct WorkflowSnapshotQuery {
    limit: Option<usize>,
}

async fn get_workflow(
    State(state): State<ControlPlaneState>,
    Path(session_id): Path<String>,
    Query(query): Query<WorkflowSnapshotQuery>,
) -> Response {
    match state.svc.workflow_snapshot(&session_id, query.limit).await {
        Ok(snapshot) => snake_json_response(Ok(snapshot)),
        Err(error) => dto::application_error_response(&error),
    }
}

/// Whether the request carries a non-empty `Idempotency-Key` header. Every
/// mutating control-plane route requires one so a transport retry can never
/// double-create the same effect.
fn has_idempotency_key(headers: &HeaderMap) -> bool {
    headers
        .get("Idempotency-Key")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|key| !key.trim().is_empty())
}

fn missing_idempotency_key_response(route: &str) -> Response {
    dto::error_response(
        StatusCode::BAD_REQUEST,
        "missing_idempotency_key",
        format!("{route} requires a non-empty Idempotency-Key header"),
    )
}

/// The `Idempotency-Key` header value, already proven present by the caller.
fn idempotency_key(headers: &HeaderMap) -> String {
    headers
        .get("Idempotency-Key")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

async fn start_workflow(
    State(state): State<ControlPlaneState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    with_idempotency_named(
        &state,
        &headers,
        &body,
        "workflow.start",
        |state, body| async move {
            // The admission ticket is held across the whole start, so the shutdown
            // drain observes an in-flight start and a quiescing runtime refuses it.
            let _ticket = match state.admit_work(crate::lifecycle::WorkKind::WorkflowStart) {
                Ok(ticket) => ticket,
                Err(refusal) => return refusal.into_response(),
            };
            let mut request: WorkflowStartRequest = match serde_json::from_str(&body) {
                Ok(request) => request,
                Err(error) => {
                    return dto::error_response(
                        StatusCode::BAD_REQUEST,
                        "invalid_input",
                        format!("Invalid start request: {}", error),
                    );
                }
            };
            // The path parameter is authoritative for the target session.
            request.session_id = session_id;
            match state.svc.workflow_start(request).await {
                Ok(result) => (
                    StatusCode::OK,
                    Json(serde_json::json!({ "session_id": result })),
                )
                    .into_response(),
                Err(error) => dto::application_error_response(&error),
            }
        },
    )
    .await
}

async fn signal_workflow(
    State(state): State<ControlPlaneState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    with_idempotency_named(
        &state,
        &headers,
        &body,
        "workflow.signal",
        |state, body| async move {
            // A signal can resume a waiting session, so it is fenced like a start.
            let _ticket = match state.admit_work(crate::lifecycle::WorkKind::WorkflowResume) {
                Ok(ticket) => ticket,
                Err(refusal) => return refusal.into_response(),
            };
            // The signal body is forwarded verbatim; typed signal validation stays
            // in the application service (INV-3).
            match state.svc.workflow_signal(&session_id, body).await {
                Ok(result) => (
                    StatusCode::OK,
                    Json(serde_json::json!({ "session_id": session_id, "result": result })),
                )
                    .into_response(),
                Err(error) => dto::application_error_response(&error),
            }
        },
    )
    .await
}

async fn stop_workflow(
    State(state): State<ControlPlaneState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    with_idempotency(&state, &headers, &body, |state, _body| async move {
        match state.svc.workflow_stop(&session_id).await {
            Ok(()) => (
                StatusCode::OK,
                Json(serde_json::json!({ "session_id": session_id, "stopped": true })),
            )
                .into_response(),
            Err(error) => dto::application_error_response(&error),
        }
    })
    .await
}

async fn list_events(
    State(state): State<ControlPlaneState>,
    Path(session_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let after = match params.get("after") {
        None => None,
        Some(raw) => match raw.parse::<i64>() {
            Ok(value) => Some(value),
            Err(_) => {
                return dto::error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_input",
                    "The 'after' parameter must be a durable event ID (integer)".to_string(),
                );
            }
        },
    };
    let limit = match params.get("limit") {
        None => None,
        Some(raw) => match raw.parse::<u32>() {
            Ok(value) => Some(value),
            Err(_) => {
                return dto::error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_input",
                    "The 'limit' parameter must be a positive integer".to_string(),
                );
            }
        },
    };

    let query = WorkflowEventsQuery {
        session_id,
        after,
        limit,
    };
    match state.svc.workflow_events(query).await {
        Ok(events) => snake_json_response(serde_json::to_value(&events)),
        Err(error) => dto::application_error_response(&error),
    }
}

// ---------------------------------------------------------------------------
// Client WebView capability bridge (U-7)
// ---------------------------------------------------------------------------
//
// The desktop's `web_fetch`/`web_search` tools are backed by a Tauri WebView,
// which the runtime must never link. The only sanctioned way for the runtime to
// reach such a capability is an explicit client bridge. The runtime exposes a
// closed, web-only allowlist and a typed invocation request; a live invocation
// additionally requires the opaque bridge-session credential, so a bearer-only
// client such as `cscli` cannot trigger a Tauri WebView.
//
// It is deliberately not a generic RPC: the capability set is allowlisted, the
// request schema is typed and rejects undeclared arguments, and anything outside
// the allowlist is refused with `forbidden`.

/// Read-only route listing the fixed client WebView capability registry.
pub const CLIENT_CAPABILITIES_PATH: &str = "/control/v1/client-capabilities";

/// The closed allowlist of client capabilities the runtime may describe or
/// invoke. A client bridge is web-only by contract, so it can never grow into a
/// general-purpose execution surface.
pub const CLIENT_CAPABILITY_ALLOWLIST: [&str; 2] = ["web_fetch", "web_search"];

/// Stable error code for a web capability whose client bridge is not declared.
pub const CLIENT_BRIDGE_UNAVAILABLE: &str = "unavailable";

/// How long an accepted bridge invocation may wait for the client's result.
#[cfg(all(test, not(feature = "desktop")))]
const CLIENT_CAPABILITY_INVOKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// One entry of the client WebView capability registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientCapabilityView {
    /// Stable capability name (`web_fetch`, `web_search`).
    pub name: String,
    /// Capability family; always `web` for a client bridge.
    pub kind: String,
    /// Lifecycle status; `unavailable` until a client declares a live bridge.
    pub status: String,
    /// Whether executing the capability requires a client bridge.
    pub requires_client_bridge: bool,
    /// Whether a client has declared a live bridge for this instance.
    pub bridge_declared: bool,
    /// Stable, non-secret explanation of the status.
    pub detail: String,
}

/// The `GET /control/v1/client-capabilities` response body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientCapabilitiesResponse {
    /// The fixed capability registry.
    pub capabilities: Vec<ClientCapabilityView>,
}

/// The static, all-unavailable client WebView capability registry.
///
/// Used when no live bridge registry exists: the desktop in-process control
/// plane, and a desktop-free plane that owns no lease lifecycle (so it could
/// never prove a bridge). A client learns the exact closed set, that each entry
/// requires a client bridge, and why it is currently unavailable.
pub fn client_capability_registry() -> Vec<ClientCapabilityView> {
    CLIENT_CAPABILITY_ALLOWLIST
        .iter()
        .map(|name| ClientCapabilityView {
            name: (*name).to_string(),
            kind: "web".to_string(),
            status: CLIENT_BRIDGE_UNAVAILABLE.to_string(),
            requires_client_bridge: true,
            bridge_declared: false,
            detail: format!(
                "`{name}` executes only through a client WebView bridge, and this runtime has no declared client bridge"
            ),
        })
        .collect()
}

/// `GET /control/v1/client-capabilities` — read-only capability registry.
///
/// The desktop plane has no runtime-owned bridge registry, so it reports the
/// static all-unavailable set; the standalone runtime reports its live
/// lease-bound declaration instead.
#[cfg(feature = "desktop")]
async fn list_client_capabilities() -> Response {
    snake_json_response(serde_json::to_value(ClientCapabilitiesResponse {
        capabilities: client_capability_registry(),
    }))
}

/// The runtime-owned read-only compatibility view is retained for existing
/// clients, but production web execution is not routed through this bridge.
/// The live bridge projection is compiled only for protocol regression tests;
/// production reports the fixed provider as unavailable unless its MCP status
/// is queried through the canonical MCP surface.
#[cfg(not(feature = "desktop"))]
async fn list_client_capabilities(State(state): State<ControlPlaneState>) -> Response {
    #[cfg(test)]
    let capabilities = if state.runtime.is_some() {
        state.bridge.capability_registry()
    } else {
        client_capability_registry()
    };
    #[cfg(not(test))]
    let capabilities = {
        let _ = state;
        client_capability_registry()
    };
    snake_json_response(serde_json::to_value(ClientCapabilitiesResponse {
        capabilities,
    }))
}

/// `POST /control/v1/client-capabilities/{capability}/invoke` — typed,
/// allowlisted invocation of one client WebView capability.
///
/// The desktop plane owns no bridge, so a valid request still answers the
/// structured `unavailable` that no client can execute here.
#[cfg(all(test, feature = "desktop"))]
async fn invoke_client_capability(Path(capability): Path<String>, body: String) -> Response {
    if let Err(response) = validate_client_capability_invoke(&capability, &body) {
        return response;
    }
    unavailable_client_capability_response(&capability)
}

/// `POST /control/v1/client-capabilities/{capability}/invoke` — dispatch one
/// typed invocation through the live client bridge.
///
/// Bearer-protected, and every accepted invocation must match the capability's
/// declared schema. A capability outside the allowlist is refused with
/// `403 forbidden`, a body that violates the typed schema with `400
/// invalid_input`, and an accepted request with no live bridge answers `503
/// unavailable`. A live bridge dispatches the request, waits for the typed
/// result, and maps the client's terminal status onto the wire: `ok` returns the
/// typed result, `error`/`cancelled` return a structured error, and a missing
/// result before the deadline returns `504`.
#[cfg(all(test, not(feature = "desktop")))]
async fn invoke_client_capability(
    State(state): State<ControlPlaneState>,
    Path(capability): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let arguments = match validate_client_capability_invoke(&capability, &body) {
        Ok(arguments) => arguments,
        Err(response) => return response,
    };
    let Some(_runtime) = state.runtime.as_ref() else {
        return unavailable_client_capability_response(&capability);
    };
    let session_token = match super::client_bridge::bridge_session_header(&headers) {
        Ok(token) => token,
        Err(error) => return error.into_http_response(),
    };
    let session_id = match state
        .bridge
        .session_for_capability_with_token(&capability, session_token)
    {
        Ok(session_id) => session_id,
        Err(error) => return error.into_http_response(),
    };
    let receiver = match state.bridge.enqueue(
        &session_id,
        &capability,
        chatspeed_contracts::BRIDGE_SCHEMA_VERSION,
        arguments,
        CLIENT_CAPABILITY_INVOKE_TIMEOUT,
    ) {
        Ok(receiver) => receiver,
        Err(error) => return error.into_http_response(),
    };
    match tokio::time::timeout(CLIENT_CAPABILITY_INVOKE_TIMEOUT, receiver).await {
        Ok(Ok(super::client_bridge::BridgeOutcome::Completed(result))) => match result.status {
            ClientCapabilityStatus::Ok => (StatusCode::OK, Json(result)).into_response(),
            ClientCapabilityStatus::Error => dto::error_response(
                StatusCode::BAD_GATEWAY,
                "capability_error",
                result
                    .error
                    .as_ref()
                    .map(|error| error.message.clone())
                    .unwrap_or_else(|| "the client capability failed".to_string()),
            ),
            ClientCapabilityStatus::Cancelled => dto::error_response(
                StatusCode::CONFLICT,
                "cancelled",
                result
                    .error
                    .as_ref()
                    .map(|error| error.message.clone())
                    .unwrap_or_else(|| "the client capability was cancelled".to_string()),
            ),
        },
        // The bridge vanished (unregister, disconnect or lease expiry) before a
        // result arrived: fail closed, never fabricate a result.
        Ok(Ok(super::client_bridge::BridgeOutcome::Failed(error))) => dto::error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            error.message,
        ),
        Ok(Err(_cancelled)) => unavailable_client_capability_response(&capability),
        Err(_elapsed) => dto::error_response(
            StatusCode::GATEWAY_TIMEOUT,
            "capability_timeout",
            format!("Client capability `{capability}` did not complete before its deadline"),
        ),
    }
}

/// The structured `unavailable` response for a capability with no live bridge.
#[cfg(test)]
fn unavailable_client_capability_response(capability: &str) -> Response {
    dto::error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        CLIENT_BRIDGE_UNAVAILABLE,
        format!(
            "Client capability `{capability}` is unavailable: no live client WebView bridge declares it for this runtime"
        ),
    )
}

/// Validates a typed invocation body against the capability's declared schema.
///
/// Returns the validated arguments object on success, or `Err(Response)` for a
/// capability outside the allowlist (`forbidden`) or a body that violates the
/// typed schema (`invalid_input`). The typed gate itself is the shared
/// [`chatspeed_contracts::validate_capability_arguments`], so the control plane,
/// the desktop dispatcher and the desktop-free web tools accept exactly the same
/// schema instead of maintaining divergent allowlists.
#[cfg(test)]
fn validate_client_capability_invoke(
    capability: &str,
    body: &str,
) -> Result<serde_json::Value, Response> {
    if !CLIENT_CAPABILITY_ALLOWLIST.contains(&capability) {
        return Err(dto::error_response(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!(
                "`{capability}` is not an allowlisted web client capability; the runtime bridges web capabilities only"
            ),
        ));
    }

    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|error| invalid_invoke(format!("the request body is not valid JSON: {error}")))?;
    let object = value
        .as_object()
        .ok_or_else(|| invalid_invoke("the request body must be a JSON object".to_string()))?;

    chatspeed_contracts::validate_capability_arguments(capability, object)
        .map_err(|error| invalid_invoke(error.message))?;
    Ok(value)
}

/// Builds the `invalid_input` response for a malformed invocation body.
#[cfg(test)]
fn invalid_invoke(message: String) -> Response {
    dto::error_response(
        StatusCode::BAD_REQUEST,
        "invalid_input",
        format!("Invalid client capability request: {message}"),
    )
}

/// `GET /control/v1/skill-targets` — the closed Skill install-target registry.
async fn list_skill_targets(State(state): State<ControlPlaneState>) -> Response {
    snake_json_response(serde_json::to_value(state.svc.capability().skill_targets()))
}

/// `GET /control/v1/skills` — the Agent Skill inventory and every target.
///
/// The inventory travels with the target list because both come from one scan:
/// a client that fetched them separately could observe two different states.
async fn list_capability_skills(State(state): State<ControlPlaneState>) -> Response {
    match state.svc.capability().skill_inventory() {
        Ok(inventory) => snake_json_response(serde_json::to_value(&inventory)),
        Err(error) => dto::capability_error_response(&error),
    }
}

/// `GET /control/v1/mcp-servers` — MCP desired/runtime/tools read projection.
async fn list_capability_mcp_servers(State(state): State<ControlPlaneState>) -> Response {
    match state.svc.capability().mcp_servers().await {
        Ok(servers) => snake_json_response(serde_json::to_value(&servers)),
        Err(error) => dto::capability_error_response(&error),
    }
}

/// `GET /control/v1/capability-operations/{operation_id}` — one durable
/// capability operation, including its redacted request/result projection.
async fn get_capability_operation(
    State(state): State<ControlPlaneState>,
    Path(operation_id): Path<String>,
) -> Response {
    match state.svc.capability().operation(&operation_id) {
        Ok(operation) => snake_json_response(serde_json::to_value(&operation)),
        Err(error) => dto::capability_error_response(&error),
    }
}

/// `GET /control/v1/capability-doctor` — journal/ownership/runtime/staging
/// drift. Report-only: it never mutates anything.
async fn get_capability_doctor(State(state): State<ControlPlaneState>) -> Response {
    match state.svc.capability().doctor().await {
        Ok(report) => snake_json_response(serde_json::to_value(&report)),
        Err(error) => dto::capability_error_response(&error),
    }
}

/// `POST /control/v1/capability-doctor/reconcile` — evidence-driven convergence.
///
/// Bearer-protected and idempotency-required. It finalizes only durable, proven
/// interrupted effects (a quarantined Skill move, orphaned private staging, or
/// an MCP effect whose persistence and runtime both prove it); anything whose
/// effect state cannot be proven stays `needs_reconcile` and is never retried
/// blindly or deleted on a guess (AC-2/AC-7/INV-8).
async fn reconcile_capability(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("capability:reconcile");
    }
    with_idempotency(&state, &headers, &body, |state, _body| async move {
        match state.svc.capability().reconcile().await {
            Ok(report) => snake_json_response(serde_json::to_value(&report)),
            Err(error) => dto::capability_error_response(&error),
        }
    })
    .await
}

/// `POST /control/v1/skill-check` — the standalone, non-LLM Skill check.
///
/// The body *is* the structured source document (`{"kind": ...}`), so a caller
/// cannot smuggle extra directives past the source contract. A check performs
/// no target effect, so it needs no idempotency key; the same call is what
/// authorizes an install (AC-6/INV-4).
async fn check_capability_skill(State(state): State<ControlPlaneState>, body: String) -> Response {
    let source: serde_json::Value = match serde_json::from_str(&body) {
        Ok(value) => value,
        Err(error) => {
            return dto::error_response(
                StatusCode::BAD_REQUEST,
                "invalid_input",
                format!("Invalid skill source document: {error}"),
            );
        }
    };
    match state.svc.capability().skill_check(&source).await {
        Ok(report) => snake_json_response(serde_json::to_value(&report)),
        Err(error) => dto::capability_error_response(&error),
    }
}

/// `POST /control/v1/skill-install` — installs a checked Skill.
///
/// Bearer-protected and idempotency-required. The key is the durable
/// `(actor_scope, idempotency_key)` journal scope, so a retry after a crash
/// replays the recorded operation instead of touching a target twice (AC-2).
async fn install_capability_skill(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("skills:install");
    }
    let key = idempotency_key(&headers);
    with_idempotency(&state, &headers, &body, |state, body| async move {
        let request: SkillInstallRequest = match serde_json::from_str(&body) {
            Ok(request) => request,
            Err(error) => {
                return dto::error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_input",
                    format!("Invalid skill install request: {error}"),
                );
            }
        };
        match state
            .svc
            .capability()
            .skill_install(
                &request.source,
                &request.targets,
                &key,
                ACTOR_SCOPE_CONTROL_PLANE,
            )
            .await
        {
            Ok(result) => snake_json_response(serde_json::to_value(&result)),
            Err(error) => dto::capability_error_response(&error),
        }
    })
    .await
}

/// `POST /control/v1/skill-uninstall` — removes managed installs.
async fn uninstall_capability_skill(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("skills:uninstall");
    }
    let key = idempotency_key(&headers);
    with_idempotency(&state, &headers, &body, |state, body| async move {
        let request: SkillUninstallRequest = match serde_json::from_str(&body) {
            Ok(request) => request,
            Err(error) => {
                return dto::error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_input",
                    format!("Invalid skill uninstall request: {error}"),
                );
            }
        };
        match state
            .svc
            .capability()
            .skill_uninstall(
                &request.skill_name,
                &request.targets,
                &key,
                ACTOR_SCOPE_CONTROL_PLANE,
            )
            .await
        {
            Ok(result) => snake_json_response(serde_json::to_value(&result)),
            Err(error) => dto::capability_error_response(&error),
        }
    })
    .await
}

/// An explicit install request: the source document plus the target selection.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillInstallRequest {
    source: serde_json::Value,
    #[serde(default)]
    targets: Vec<String>,
}

/// An explicit uninstall request.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillUninstallRequest {
    skill_name: String,
    #[serde(default)]
    targets: Vec<String>,
}

/// Maps a plugin service failure to a stable HTTP status and envelope code.
///
/// The service's own code is preserved on the wire so a client branches on the
/// exact token the runtime produced. The message is the service's non-secret
/// diagnostic; a plugin root is the only path a caller ever receives and it
/// travels in the inventory body, never in an error.
#[cfg(feature = "plugin-service")]
fn plugin_error_response(error: &crate::plugin_types::PluginError) -> Response {
    use crate::plugin_types::plugin_code;
    let (status, code) = match error.code.as_str() {
        plugin_code::INVALID_MANIFEST => (StatusCode::BAD_REQUEST, plugin_code::INVALID_MANIFEST),
        plugin_code::NOT_INSTALLED => (StatusCode::NOT_FOUND, plugin_code::NOT_INSTALLED),
        plugin_code::UNAVAILABLE => (StatusCode::SERVICE_UNAVAILABLE, plugin_code::UNAVAILABLE),
        plugin_code::REFUSED => (StatusCode::CONFLICT, plugin_code::REFUSED),
        plugin_code::CONFLICT => (StatusCode::CONFLICT, plugin_code::CONFLICT),
        plugin_code::IO => (StatusCode::INTERNAL_SERVER_ERROR, plugin_code::IO),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, plugin_code::INTERNAL),
    };
    dto::error_response(status, code, error.message.clone())
}

/// `GET /control/v1/plugins/agent-skills` — the static bundle inventory.
///
/// Read-only and non-durable: it reports the state the runtime can prove and
/// never creates, reads or removes the managed skills directory.
#[cfg(feature = "plugin-service")]
async fn get_agent_skills_plugin(State(state): State<ControlPlaneState>) -> Response {
    match state.svc.plugin().inventory() {
        Ok(inventory) => snake_json_response(serde_json::to_value(&inventory)),
        Err(error) => plugin_error_response(&error),
    }
}

/// `GET /control/v1/plugins/{plugin_id}/ui/{asset_path}` — a verified static UI asset.
#[cfg(feature = "plugin-service")]
async fn get_plugin_ui_asset(
    State(state): State<ControlPlaneState>,
    Path((plugin_id, asset_path)): Path<(String, String)>,
) -> Response {
    match state.svc.plugin().read_ui_asset(&plugin_id, &asset_path) {
        Ok(asset) => Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, asset.content_type)
            .header(CACHE_CONTROL, "no-store")
            .header(
                CONTENT_SECURITY_POLICY,
                "default-src 'self'; object-src 'none'; base-uri 'none'",
            )
            .header(ETAG, format!("\"{}\"", asset.content_digest))
            .body(Body::from(asset.bytes))
            .unwrap_or_else(|_| {
                dto::error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "failed to build plugin UI response".to_string(),
                )
            }),
        Err(_) => dto::error_response(
            StatusCode::NOT_FOUND,
            "plugin_ui_refused",
            "the plugin UI resource is unavailable".to_string(),
        ),
    }
}

/// The exact body a plugin lifecycle mutation accepts.
///
/// The plugin routes take no parameters — no path, no shell string, no generic
/// command envelope — so the body must be an empty JSON object (or empty) and an
/// unknown field is refused instead of ignored. A client can never smuggle
/// input the typed facade would not read.
#[cfg(feature = "plugin-service")]
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct PluginMutationBody {}

/// Validates a plugin mutation body, refusing anything but an empty object.
#[cfg(feature = "plugin-service")]
fn parse_plugin_mutation_body(body: &str) -> Result<(), Response> {
    if body.trim().is_empty() {
        return Ok(());
    }
    serde_json::from_str::<PluginMutationBody>(body)
        .map(|_| ())
        .map_err(|error| {
            dto::error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                format!("Invalid plugin mutation request: {error}"),
            )
        })
}

/// `POST /control/v1/plugins/agent-skills/load` — stages, verifies and
/// atomically publishes the embedded bundle.
#[cfg(feature = "plugin-service")]
async fn load_agent_skills_plugin(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("plugins:load");
    }
    with_idempotency(&state, &headers, &body, |state, body| async move {
        if let Err(response) = parse_plugin_mutation_body(&body) {
            return response;
        }
        match state.svc.plugin().load() {
            Ok(inventory) => snake_json_response(serde_json::to_value(&inventory)),
            Err(error) => plugin_error_response(&error),
        }
    })
    .await
}

/// `POST /control/v1/plugins/agent-skills/disable` — marks the installed
/// bundle disabled without touching its assets.
#[cfg(feature = "plugin-service")]
async fn disable_agent_skills_plugin(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("plugins:disable");
    }
    with_idempotency(&state, &headers, &body, |state, body| async move {
        if let Err(response) = parse_plugin_mutation_body(&body) {
            return response;
        }
        match state.svc.plugin().disable() {
            Ok(inventory) => snake_json_response(serde_json::to_value(&inventory)),
            Err(error) => plugin_error_response(&error),
        }
    })
    .await
}

/// `POST /control/v1/plugins/agent-skills/uninstall` — removes only the
/// plugin-owned bundle; never the managed skills directory or any target.
#[cfg(feature = "plugin-service")]
async fn uninstall_agent_skills_plugin(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("plugins:uninstall");
    }
    with_idempotency(&state, &headers, &body, |state, body| async move {
        if let Err(response) = parse_plugin_mutation_body(&body) {
            return response;
        }
        match state.svc.plugin().uninstall() {
            Ok(inventory) => snake_json_response(serde_json::to_value(&inventory)),
            Err(error) => plugin_error_response(&error),
        }
    })
    .await
}

/// `POST /control/v1/mcp-install` — registers one MCP server, always disabled.
///
/// The body *is* the strict descriptor (`{"name": ..., "transport": ...}`), so an
/// unknown or malformed field is refused rather than quietly defaulted (AC-9).
/// Installation performs no runtime and no network effect; starting is the
/// separate `mcp-enable` operation below.
async fn install_capability_mcp(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("mcp:install");
    }
    let key = idempotency_key(&headers);
    with_idempotency(&state, &headers, &body, |state, body| async move {
        // Installing and starting an MCP server is runtime work: fence it so a
        // quiescing runtime refuses to start a server it could not drain.
        let _ticket = match state.admit_work(crate::lifecycle::WorkKind::CapabilityStart) {
            Ok(ticket) => ticket,
            Err(refusal) => return refusal.into_response(),
        };
        let descriptor: serde_json::Value = match serde_json::from_str(&body) {
            Ok(value) => value,
            Err(error) => {
                return dto::error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_input",
                    format!("Invalid MCP descriptor: {error}"),
                );
            }
        };
        match state
            .svc
            .capability()
            .mcp_install(&descriptor, &key, ACTOR_SCOPE_CONTROL_PLANE)
            .await
        {
            Ok(result) => snake_json_response(serde_json::to_value(&result)),
            Err(error) => dto::capability_error_response(&error),
        }
    })
    .await
}

/// `POST /control/v1/mcp-uninstall` — disables, confirms the stop, then deletes.
async fn uninstall_capability_mcp(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("mcp:uninstall");
    }
    let key = idempotency_key(&headers);
    with_idempotency(&state, &headers, &body, |state, body| async move {
        let id = match parse_mcp_id(&body) {
            Ok(id) => id,
            Err(response) => return response,
        };
        match state
            .svc
            .capability()
            .mcp_uninstall(id, &key, ACTOR_SCOPE_CONTROL_PLANE)
            .await
        {
            Ok(result) => snake_json_response(serde_json::to_value(&result)),
            Err(error) => dto::capability_error_response(&error),
        }
    })
    .await
}

/// `POST /control/v1/mcp-enable` — desired enabled plus a bounded start.
async fn enable_capability_mcp(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("mcp:enable");
    }
    let key = idempotency_key(&headers);
    with_idempotency(&state, &headers, &body, |state, body| async move {
        // Starting an MCP server is runtime work: fence it.
        let _ticket = match state.admit_work(crate::lifecycle::WorkKind::CapabilityStart) {
            Ok(ticket) => ticket,
            Err(refusal) => return refusal.into_response(),
        };
        let id = match parse_mcp_id(&body) {
            Ok(id) => id,
            Err(response) => return response,
        };
        match state
            .svc
            .capability()
            .mcp_enable(id, &key, ACTOR_SCOPE_CONTROL_PLANE)
            .await
        {
            Ok(result) => snake_json_response(serde_json::to_value(&result)),
            Err(error) => dto::capability_error_response(&error),
        }
    })
    .await
}

/// `POST /control/v1/mcp-disable` — desired disabled plus a confirmed stop.
async fn disable_capability_mcp(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("mcp:disable");
    }
    let key = idempotency_key(&headers);
    with_idempotency(&state, &headers, &body, |state, body| async move {
        let id = match parse_mcp_id(&body) {
            Ok(id) => id,
            Err(response) => return response,
        };
        match state
            .svc
            .capability()
            .mcp_disable(id, &key, ACTOR_SCOPE_CONTROL_PLANE)
            .await
        {
            Ok(result) => snake_json_response(serde_json::to_value(&result)),
            Err(error) => dto::capability_error_response(&error),
        }
    })
    .await
}

/// `POST /control/v1/mcp-restart` — one stop-then-start operation.
async fn restart_capability_mcp(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("mcp:restart");
    }
    let key = idempotency_key(&headers);
    with_idempotency(&state, &headers, &body, |state, body| async move {
        // Restarting is a stop-then-start, so it starts a server: fence it.
        let _ticket = match state.admit_work(crate::lifecycle::WorkKind::CapabilityStart) {
            Ok(ticket) => ticket,
            Err(refusal) => return refusal.into_response(),
        };
        let id = match parse_mcp_id(&body) {
            Ok(id) => id,
            Err(response) => return response,
        };
        match state
            .svc
            .capability()
            .mcp_restart(id, &key, ACTOR_SCOPE_CONTROL_PLANE)
            .await
        {
            Ok(result) => snake_json_response(serde_json::to_value(&result)),
            Err(error) => dto::capability_error_response(&error),
        }
    })
    .await
}

/// `POST /control/v1/mcp-refresh` — re-lists tools without invoking any.
async fn refresh_capability_mcp(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("mcp:refresh");
    }
    let key = idempotency_key(&headers);
    with_idempotency(&state, &headers, &body, |state, body| async move {
        let id = match parse_mcp_id(&body) {
            Ok(id) => id,
            Err(response) => return response,
        };
        match state
            .svc
            .capability()
            .mcp_refresh_tools(id, &key, ACTOR_SCOPE_CONTROL_PLANE)
            .await
        {
            Ok(result) => snake_json_response(serde_json::to_value(&result)),
            Err(error) => dto::capability_error_response(&error),
        }
    })
    .await
}

/// `GET /control/v1/mcp-tools` — the cached tool list of one server.
///
/// Reads what the runtime already holds; it never starts a server and never
/// invokes a tool (AC-11).
async fn get_capability_mcp_tools(
    State(state): State<ControlPlaneState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let id = match query_id(&params, "id") {
        Ok(id) => id,
        Err(response) => return response,
    };
    match state.svc.capability().mcp_tools(id).await {
        Ok(snapshot) => snake_json_response(serde_json::to_value(&snapshot)),
        Err(error) => dto::capability_error_response(&error),
    }
}

/// `GET /control/v1/mcp-status` — one bounded status check of one server.
async fn get_capability_mcp_status(
    State(state): State<ControlPlaneState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let id = match query_id(&params, "id") {
        Ok(id) => id,
        Err(response) => return response,
    };
    match state.svc.capability().mcp_status(id).await {
        Ok(view) => snake_json_response(serde_json::to_value(&view)),
        Err(error) => dto::capability_error_response(&error),
    }
}

/// `GET /control/v1/mcp-records` — the legacy editable MCP records.
///
/// Returns the secret-free `Mcp` shape the desktop page edits (command/args/
/// url/proxy/timeout/disabled_tools), with the live runtime status overlaid from
/// the runtime's own observation instead of a client-local tool manager. A
/// runtime that cannot answer leaves every status null rather than fabricating
/// one (INV-7). This is the only list the desktop adapter may return.
async fn list_capability_mcp_records(State(state): State<ControlPlaneState>) -> Response {
    let mut records = match state.svc.capability().mcp_records_redacted().await {
        Ok(records) => records,
        Err(error) => return dto::capability_error_response(&error),
    };
    if let Ok(views) = state.svc.capability().mcp_servers().await {
        overlay_runtime_status(&mut records, &views);
    }
    snake_json_response(serde_json::to_value(&records))
}

/// `GET /control/v1/mcp-record?id=` — one secret-free editable MCP record.
///
/// The desktop `add`/`update`/tool-state commands read the record back through
/// this route so the page never sees a secret (AC-13).
async fn get_capability_mcp_record(
    State(state): State<ControlPlaneState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let id = match query_id(&params, "id") {
        Ok(id) => id,
        Err(response) => return response,
    };
    match state.svc.capability().mcp_record_redacted(id).await {
        Ok(Some(record)) => snake_json_response(serde_json::to_value(&record)),
        Ok(None) => dto::error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("MCP server {id} does not exist"),
        ),
        Err(error) => dto::capability_error_response(&error),
    }
}

/// `POST /control/v1/mcp-update` — the config-shaped MCP update.
///
/// Bearer-protected and idempotency-required. It reaches the same `mcp_update`
/// operation every adapter uses; because the desktop form edits a whole
/// `McpServerConfig`, an omitted secret is preserved by the service rather than
/// deleted (AC-13).
async fn update_capability_mcp(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("mcp:update");
    }
    let key = idempotency_key(&headers);
    with_idempotency(&state, &headers, &body, |state, body| async move {
        let request: McpUpdateRequest = match serde_json::from_str(&body) {
            Ok(request) => request,
            Err(error) => {
                return dto::error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_input",
                    format!("Invalid MCP update request: {error}"),
                );
            }
        };
        match state
            .svc
            .capability()
            .mcp_update(
                request.id,
                &request.name,
                &request.description,
                request.config,
                request.disabled,
                &key,
                ACTOR_SCOPE_CONTROL_PLANE,
            )
            .await
        {
            Ok(result) => snake_json_response(serde_json::to_value(&result)),
            Err(error) => dto::capability_error_response(&error),
        }
    })
    .await
}

/// `GET /control/v1/mcp-tool-declarations?id=` — the typed cached declarations.
///
/// Unlike the JSON `mcp-tools` snapshot this returns the exact
/// `MCPToolDeclaration` list (including `output_schema`), which is what the
/// desktop command wire already exposes. The declaration type serializes with
/// camelCase keys and an opaque schema `Value`, so the response is emitted in its
/// own canonical serde shape instead of being re-cased by the snake_case wire
/// normalizer, which would corrupt the embedded JSON Schema.
async fn get_capability_mcp_tool_declarations(
    State(state): State<ControlPlaneState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let id = match query_id(&params, "id") {
        Ok(id) => id,
        Err(response) => return response,
    };
    match state.svc.capability().mcp_tool_declarations(id).await {
        Ok(declarations) => match serde_json::to_value(&declarations) {
            Ok(value) => Json(value).into_response(),
            Err(error) => dto::error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                format!("Failed to serialize response: {error}"),
            ),
        },
        Err(error) => dto::capability_error_response(&error),
    }
}

/// `POST /control/v1/mcp-tool-status` — enable or disable one cached tool.
async fn set_capability_mcp_tool_status(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("mcp:tool-status");
    }
    let key = idempotency_key(&headers);
    with_idempotency(&state, &headers, &body, |state, body| async move {
        let request: McpToolStatusRequest = match serde_json::from_str(&body) {
            Ok(request) => request,
            Err(error) => {
                return dto::error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_input",
                    format!("Invalid MCP tool status request: {error}"),
                );
            }
        };
        match state
            .svc
            .capability()
            .mcp_set_tool_disabled(
                request.id,
                &request.tool_name,
                request.disabled,
                &key,
                ACTOR_SCOPE_CONTROL_PLANE,
            )
            .await
        {
            Ok(result) => snake_json_response(serde_json::to_value(&result)),
            Err(error) => dto::capability_error_response(&error),
        }
    })
    .await
}

/// `POST /control/v1/mcp-call` — manually invokes one cached tool of one running
/// server.
///
/// Deliberately non-durable and non-idempotent: a manual invocation is a
/// one-shot action, so the route opens no journal and requires no
/// `Idempotency-Key`. The shared service validates the record, the runtime state,
/// the tool ownership and the disabled flag before the call, and the exact
/// serialized MCP result is returned unchanged — re-casing it to the snake_case
/// wire would corrupt the tool payload (AC-11).
async fn call_capability_mcp_tool(
    State(state): State<ControlPlaneState>,
    body: String,
) -> Response {
    let request: McpCallRequest = match serde_json::from_str(&body) {
        Ok(request) => request,
        Err(error) => {
            return dto::error_response(
                StatusCode::BAD_REQUEST,
                "invalid_input",
                format!("Invalid MCP call request: {error}"),
            );
        }
    };
    match state
        .svc
        .capability()
        .mcp_call(request.id, &request.tool_name, request.arguments)
        .await
    {
        // Bypass the snake_case normalizer on purpose: the MCP result is opaque
        // and must reach the caller byte-for-byte.
        Ok(result) => Json(result).into_response(),
        Err(error) => dto::capability_error_response(&error),
    }
}

/// The explicit manual MCP invocation request body.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct McpCallRequest {
    id: i64,
    tool_name: String,
    /// Defaults to `null`, which the service refuses as a non-object argument
    /// document.
    #[serde(default)]
    arguments: serde_json::Value,
}

/// Overlays the runtime's observed status onto the secret-free records.
///
/// Only a server the runtime actually answered for gets a status; a server left
/// `unknown` (the runtime did not answer) keeps a null status, so an unobserved
/// runtime is never reported as stopped (INV-7).
fn overlay_runtime_status(records: &mut [Mcp], views: &[McpServerView]) {
    for record in records.iter_mut() {
        let Some(view) = views.iter().find(|view| view.name == record.name) else {
            continue;
        };
        if view.runtime.observed {
            record.status = observed_status(&view.runtime.state);
        }
    }
}

/// Maps one observed runtime state name onto the public legacy status.
///
/// An `error` state carries no message: the runtime read model never keeps the
/// free-text failure, so the legacy status cannot either (AC-13).
fn observed_status(state: &str) -> Option<McpStatus> {
    match state {
        "starting" => Some(McpStatus::Starting),
        "connected" => Some(McpStatus::Connected),
        "running" => Some(McpStatus::Running),
        "stopped" => Some(McpStatus::Stopped),
        "error" => Some(McpStatus::Error(
            crate::capability::redaction::REDACTED.to_string(),
        )),
        _ => None,
    }
}

/// The explicit config-shaped MCP update request body.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct McpUpdateRequest {
    id: i64,
    name: String,
    description: String,
    config: crate::mcp::client::McpServerConfig,
    disabled: bool,
}

/// The explicit MCP tool enable/disable request body.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct McpToolStatusRequest {
    id: i64,
    tool_name: String,
    disabled: bool,
}

/// The `{"id": ...}` body shared by the MCP mutation routes.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct McpIdRequest {
    id: i64,
}

/// Parses an MCP mutation body into the target record id.
fn parse_mcp_id(body: &str) -> Result<i64, Response> {
    serde_json::from_str::<McpIdRequest>(body)
        .map(|request| request.id)
        .map_err(|error| {
            dto::error_response(
                StatusCode::BAD_REQUEST,
                "invalid_input",
                format!("Invalid MCP request: {error}"),
            )
        })
}

/// Parses a required numeric query parameter.
fn query_id(params: &HashMap<String, String>, key: &str) -> Result<i64, Response> {
    params
        .get(key)
        .and_then(|value| value.parse::<i64>().ok())
        .ok_or_else(|| {
            dto::error_response(
                StatusCode::BAD_REQUEST,
                "invalid_input",
                format!("A numeric `{key}` query parameter is required"),
            )
        })
}

/// Serializes a value and normalizes its keys to the HTTP snake_case wire.
fn snake_json_response(value: Result<serde_json::Value, serde_json::Error>) -> Response {
    match value {
        Ok(value) => Json(dto::to_snake_case_keys(value)).into_response(),
        Err(error) => dto::error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            format!("Failed to serialize response: {}", error),
        ),
    }
}

/// Canonical hash of a mutation body for the idempotency comparison.
///
/// A JSON body is hashed by its normalized serialization (sorted keys, no
/// insignificant whitespace), so an equivalent re-send replays instead of being
/// refused as "a different body"; a non-JSON body falls back to the raw bytes.
fn canonical_body_hash(body: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    match serde_json::from_str::<serde_json::Value>(body) {
        Ok(value) => value.to_string().hash(&mut hasher),
        Err(_) => body.hash(&mut hasher),
    }
    hasher.finish()
}

/// Executes a mutation with instance-local idempotency semantics:
/// - no `Idempotency-Key` header: execute directly;
/// - same key + same body: replay the stored response (no double effect);
/// - same key + different body: `409 conflict`;
/// - a response larger than the replay-cache bound is recorded as an explicit
///   `500` so a retry replays that failure instead of re-executing the effect.
///
/// The body comparison is a *canonical* hash: a JSON body is hashed by its
/// normalized serialization, so a re-sent equivalent body replays instead of
/// being refused as a different one.
/// Read commands must not call this at all: they bypass the replay cache, so a
/// large read response is never truncated and never conflicts on a reused key.
pub(crate) async fn with_idempotency<F, Fut, T>(
    state: &ControlPlaneState,
    headers: &HeaderMap,
    body: &str,
    execute: F,
) -> Response
where
    F: FnOnce(ControlPlaneState, String) -> Fut,
    Fut: std::future::Future<Output = T>,
    T: IntoResponse,
{
    with_idempotency_named(state, headers, body, "mutation", execute).await
}

/// Executes one mutation with an operation label retained in diagnostics.
///
/// The label is intentionally supplied by the route adapter rather than
/// inferred from a display string or request body. It changes observability
/// only; reservation, replay and execution semantics stay in one function.
pub(crate) async fn with_idempotency_named<F, Fut, T>(
    state: &ControlPlaneState,
    headers: &HeaderMap,
    body: &str,
    operation: &str,
    execute: F,
) -> Response
where
    F: FnOnce(ControlPlaneState, String) -> Fut,
    Fut: std::future::Future<Output = T>,
    T: IntoResponse,
{
    let key = match headers.get("Idempotency-Key").and_then(|v| v.to_str().ok()) {
        Some(key) if !key.trim().is_empty() => key.trim().to_string(),
        _ => {
            return execute(state.clone(), body.to_string())
                .await
                .into_response();
        }
    };

    let body_hash = canonical_body_hash(body);

    // Reserve the key atomically: concurrent identical requests either replay
    // a finished result, wait for the single in-flight execution, or conflict
    // on a different body. In-flight reservations live outside the bounded
    // replay cache and the watch channel retains the published result, so no
    // caller can hang and the mutation never executes twice per key.
    match state.idempotency.reserve(&key, body_hash) {
        Reservation::Replay(done) => replay_response(done.status, done.body),
        Reservation::Conflict => dto::error_response(
            StatusCode::CONFLICT,
            "idempotency_key_conflict",
            "The Idempotency-Key was already used with a different request body".to_string(),
        ),
        Reservation::Wait(mut rx) => {
            log::info!(
                "[ControlPlane][phase=idempotency][operation={}] Waiting for in-flight mutation result key={} body_hash={}",
                operation,
                key,
                body_hash
            );
            // A subscriber attaching after publication observes the retained
            // result immediately; otherwise wait for the single publication.
            let done = {
                let retained = rx.borrow().clone();
                if let Some(done) = retained {
                    done
                } else if rx.changed().await.is_err() {
                    log::warn!(
                        "[ControlPlane][phase=idempotency][operation={}] In-flight mutation ended without a result key={} body_hash={}",
                        operation,
                        key,
                        body_hash
                    );
                    return idempotency_failed_response();
                } else {
                    match rx.borrow().clone() {
                        Some(done) => done,
                        None => {
                            log::debug!(
                                "[ControlPlane][phase=idempotency][operation={}] In-flight mutation published no result key={} body_hash={}",
                                operation,
                                key,
                                body_hash
                            );
                            return idempotency_failed_response();
                        }
                    }
                }
            };
            replay_response(done.status, done.body)
        }
        Reservation::Execute(reservation) => {
            log::debug!(
                "[ControlPlane][phase=idempotency][operation={}] Executing mutation key={} body_hash={}",
                operation,
                key,
                body_hash
            );
            // Abort on early return or panic so waiters never hang.
            let guard = InFlightGuard {
                tracker: state.idempotency.clone(),
                key: key.clone(),
                operation: operation.to_string(),
                reservation: reservation.clone(),
                defused: false,
            };

            let response = execute(state.clone(), body.to_string())
                .await
                .into_response();
            let status = response.status();
            // Successful mutations are routine; keep non-success statuses visible.
            if status.is_success() {
                log::debug!(
                    "[ControlPlane][phase=idempotency][operation={}] Mutation handler returned key={} body_hash={} status={}",
                    operation,
                    key,
                    body_hash,
                    status
                );
            } else {
                log::info!(
                    "[ControlPlane][phase=idempotency][operation={}] Mutation handler returned key={} body_hash={} status={}",
                    operation,
                    key,
                    body_hash,
                    status
                );
            }
            // Large request bodies do not widen the retained response bound.
            // Read responses bypass capture entirely.
            let done =
                match capture_idempotency_body(response, IDEMPOTENCY_RESPONSE_MAX_BYTES).await {
                    Ok(body) => IdempotencyDone { status, body },
                    // Keep the failure under the key: the effect may have run, so
                    // a retry must not execute it again.
                    Err(failure) => failure,
                };

            state.idempotency.complete(&key, &reservation, done.clone());
            guard.defuse();

            replay_response(done.status, done.body)
        }
    }
}

/// Captures a mutation response body for the bounded idempotency replay cache.
///
/// The `limit` is passed in explicitly so the cache bound stays separate from
/// the request bound and can never be widened by a request-size change. On
/// failure it returns the explicit error response the caller must return *and*
/// cache, so an unretainable response can never become an empty success.
async fn capture_idempotency_body(
    response: Response,
    limit: usize,
) -> Result<String, IdempotencyDone> {
    match axum::body::to_bytes(response.into_body(), limit).await {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).to_string()),
        Err(_) => Err(IdempotencyDone {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            body: serde_json::json!({
                "error": {
                    "code": "idempotency_response_capture_failed",
                    "message": "The mutation response could not be retained; its effect may have applied. Retrying this key replays the failure without re-executing the mutation."
                }
            })
            .to_string(),
        }),
    }
}

/// Stable failure for callers waiting on an idempotent mutation that
/// terminated without a result.
fn idempotency_failed_response() -> Response {
    dto::error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
        "Idempotent mutation terminated without a result".to_string(),
    )
}

/// Rebuilds a stored mutation response, preserving the JSON content type.
fn replay_response(status: StatusCode, body: String) -> Response {
    (
        status,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

// --- Phase 3D local automation control-plane surface ------------------------

/// Body for `POST /control/v1/automations/{id}/update`.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AutomationUpdateBody {
    spec: crate::workflow::automation::types::AutomationSpec,
    expected_revision: i64,
}

/// Body for `POST /control/v1/automations/{id}/delete`. Destructive, so it
/// defaults to unconfirmed and refuses unless `confirm` is explicitly true.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct AutomationDeleteBody {
    #[serde(default)]
    confirm: bool,
}

fn parse_body_or_error<T: serde::de::DeserializeOwned>(
    body: &str,
    what: &str,
) -> Result<T, Response> {
    serde_json::from_str(body).map_err(|error| {
        dto::error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("Invalid {what} request: {error}"),
        )
    })
}

/// `GET /control/v1/automations` — the canonical automation list, the same
/// authority the desktop and CLI observe (AC-1/AC-9). Read-only, no key.
async fn list_automations(State(state): State<ControlPlaneState>) -> Response {
    match state.svc.automation().list() {
        Ok(views) => snake_json_response(serde_json::to_value(&views)),
        Err(error) => dto::automation_error_response(&error),
    }
}

/// `GET /control/v1/automations/{id}` — one automation, or a stable 404.
async fn get_automation(
    State(state): State<ControlPlaneState>,
    Path(automation_id): Path<String>,
) -> Response {
    match state.svc.automation().get(&automation_id) {
        Ok(Some(view)) => snake_json_response(serde_json::to_value(&view)),
        Ok(None) => dto::error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("Automation {automation_id} not found"),
        ),
        Err(error) => dto::automation_error_response(&error),
    }
}

/// `GET /control/v1/automations/{id}/runs` — the projected run lifecycle, joined
/// from the durable workflow snapshot, never from transcript text (AC-7/INV-7).
async fn list_automation_runs(
    State(state): State<ControlPlaneState>,
    Path(automation_id): Path<String>,
) -> Response {
    match state.svc.automation().runs(&automation_id) {
        Ok(runs) => snake_json_response(serde_json::to_value(&runs)),
        Err(error) => dto::automation_error_response(&error),
    }
}

/// `POST /control/v1/automation-draft` — a side-effect-free plan (INV-4). A read
/// that never mutates, so it needs no idempotency key.
async fn draft_automation(State(state): State<ControlPlaneState>, body: String) -> Response {
    let input: crate::workflow::automation::types::AutomationDraftInput =
        match parse_body_or_error(&body, "draft") {
            Ok(input) => input,
            Err(response) => return response,
        };
    match state.svc.automation().draft(input) {
        Ok(plan) => snake_json_response(serde_json::to_value(&plan)),
        Err(error) => dto::automation_error_response(&error),
    }
}

/// `POST /control/v1/automations` — creates an automation. Idempotency-required:
/// the durable receipt + the transport tracker make a retry single-effect
/// (AC-5/INV-5).
async fn create_automation(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("automations:create");
    }
    let key = idempotency_key(&headers);
    with_idempotency(&state, &headers, &body, move |state, body| async move {
        let spec: crate::workflow::automation::types::AutomationSpec =
            match parse_body_or_error(&body, "create") {
                Ok(spec) => spec,
                Err(response) => return response,
            };
        match state.svc.automation().create(
            &spec,
            crate::workflow::automation::types::AUTOMATION_ACTOR_SCOPE_CONTROL_PLANE,
            Some(&key),
        ) {
            Ok(result) => snake_json_response(serde_json::to_value(&result)),
            Err(error) => dto::automation_error_response(&error),
        }
    })
    .await
}

/// `POST /control/v1/automation-apply` — applies a previously returned plan.
async fn apply_automation(
    State(state): State<ControlPlaneState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("automation:apply");
    }
    let key = idempotency_key(&headers);
    with_idempotency(&state, &headers, &body, move |state, body| async move {
        let request: crate::workflow::automation::types::AutomationApplyRequest =
            match parse_body_or_error(&body, "apply") {
                Ok(request) => request,
                Err(response) => return response,
            };
        match state.svc.automation().apply(
            &request,
            crate::workflow::automation::types::AUTOMATION_ACTOR_SCOPE_CONTROL_PLANE,
            Some(&key),
        ) {
            Ok(result) => snake_json_response(serde_json::to_value(&result)),
            Err(error) => dto::automation_error_response(&error),
        }
    })
    .await
}

/// `POST /control/v1/automations/{id}/update` — a compare-and-set update that
/// never implicitly creates and never silently overwrites a moved revision.
async fn update_automation(
    State(state): State<ControlPlaneState>,
    Path(automation_id): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("automation:update");
    }
    let key = idempotency_key(&headers);
    with_idempotency(&state, &headers, &body, move |state, body| async move {
        let parsed: AutomationUpdateBody = match parse_body_or_error(&body, "update") {
            Ok(parsed) => parsed,
            Err(response) => return response,
        };
        match state.svc.automation().update(
            &automation_id,
            &parsed.spec,
            parsed.expected_revision,
            crate::workflow::automation::types::AUTOMATION_ACTOR_SCOPE_CONTROL_PLANE,
            Some(&key),
        ) {
            Ok(result) => snake_json_response(serde_json::to_value(&result)),
            Err(error) => dto::automation_error_response(&error),
        }
    })
    .await
}

async fn set_automation_enabled(
    state: ControlPlaneState,
    automation_id: String,
    key: String,
    enabled: bool,
) -> Response {
    // Enabling an automation can introduce new activity at any moment, so it is
    // admitted like a work claim: a quiescing runtime refuses it rather than
    // enabling work it could never run during this lifecycle.
    let _ticket = if enabled {
        match state.admit_work(crate::lifecycle::WorkKind::ManualClaim) {
            Ok(ticket) => Some(ticket),
            Err(refusal) => return refusal.into_response(),
        }
    } else {
        None
    };
    match state.svc.automation().set_enabled(
        &automation_id,
        enabled,
        None,
        crate::workflow::automation::types::AUTOMATION_ACTOR_SCOPE_CONTROL_PLANE,
        Some(&key),
    ) {
        Ok(result) => snake_json_response(serde_json::to_value(&result)),
        Err(error) => dto::automation_error_response(&error),
    }
}

/// `POST /control/v1/automations/{id}/enable`.
async fn enable_automation(
    State(state): State<ControlPlaneState>,
    Path(automation_id): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("automation:enable");
    }
    let key = idempotency_key(&headers);
    with_idempotency(&state, &headers, &body, move |state, _body| async move {
        set_automation_enabled(state, automation_id, key, true).await
    })
    .await
}

/// `POST /control/v1/automations/{id}/disable`.
async fn disable_automation(
    State(state): State<ControlPlaneState>,
    Path(automation_id): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("automation:disable");
    }
    let key = idempotency_key(&headers);
    with_idempotency(&state, &headers, &body, move |state, _body| async move {
        set_automation_enabled(state, automation_id, key, false).await
    })
    .await
}

/// `POST /control/v1/automations/{id}/run` — a manual run. Idempotency-required
/// for retry safety; the run is guarded against overlapping an active run, and
/// an accepted start is never reported as a completion (AC-6/AC-8).
async fn run_automation(
    State(state): State<ControlPlaneState>,
    Path(automation_id): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("automation:run");
    }
    let key = idempotency_key(&headers);
    with_idempotency(&state, &headers, &body, move |state, _body| async move {
        // A manual run is a work claim: fence it so a quiescing runtime refuses
        // it and the drain observes an accepted run in flight.
        let _ticket = match state.admit_work(crate::lifecycle::WorkKind::ManualClaim) {
            Ok(ticket) => ticket,
            Err(refusal) => return refusal.into_response(),
        };
        match state
            .svc
            .automation_run_with_receipt(
                &automation_id,
                crate::workflow::automation::types::AUTOMATION_ACTOR_SCOPE_CONTROL_PLANE,
                Some(&key),
            )
            .await
        {
            Ok(result) => snake_json_response(serde_json::to_value(&result)),
            Err(error) => dto::automation_error_response(&error),
        }
    })
    .await
}

/// `POST /control/v1/automations/{id}/delete` — the destructive path. Requires a
/// key and an explicit `confirm`, and refuses an active/unknown run (AC-10).
async fn delete_automation(
    State(state): State<ControlPlaneState>,
    Path(automation_id): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !has_idempotency_key(&headers) {
        return missing_idempotency_key_response("automation:delete");
    }
    let key = idempotency_key(&headers);
    with_idempotency(&state, &headers, &body, move |state, body| async move {
        let parsed: AutomationDeleteBody =
            match parse_body_or_error(body.trim(), "automation delete") {
                Ok(parsed) => parsed,
                Err(response) => return response,
            };
        match state.svc.automation().delete(
            &automation_id,
            parsed.confirm,
            crate::workflow::automation::types::AUTOMATION_ACTOR_SCOPE_CONTROL_PLANE,
            Some(&key),
        ) {
            Ok(result) => snake_json_response(serde_json::to_value(&result)),
            Err(error) => dto::automation_error_response(&error),
        }
    })
    .await
}

// The control-plane test suite below exercises the runtime HTTP adapter in the
// desktop-free build. Every case spawns its own plane over an explicit
// temporary runtime directory and serializes on the process-global
// `CHATSPEED_HOME`, so no case reads or writes the developer's real discovery
// document or data directory.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::interaction::chat_completion::ChatState;
    use crate::db::MainStore;
    use crate::libs::tsid::TsidGenerator;
    use crate::libs::window_channels::WindowChannels;
    use crate::workflow::react::client::hub::WorkflowRuntimeHub;
    use crate::workflow::react::events::{WorkflowEvent, WorkflowEventType};
    use crate::workflow::react::manager::WorkflowManager;
    use crate::workflow::react::orchestrator::{DefaultSubAgentFactory, SubAgentFactory};
    use crate::workflow::react::types::GatewayPayload;
    use std::sync::Mutex;

    /// Serializes env-dependent tests: `CHATSPEED_HOME` is process-global.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            std::env::remove_var("CHATSPEED_HOME");
        }
    }

    struct TestApp {
        handle: ControlPlaneHandle,
        svc: Arc<WorkflowApplicationService>,
        store: Arc<MainStore>,
        _dir: tempfile::TempDir,
    }

    impl TestApp {
        /// The explicit runtime directory this plane published its discovery
        /// document into. It is owned by the harness tempdir, never the
        /// developer's real `~/.chatspeed/runtime`.
        fn runtime_dir(&self) -> std::path::PathBuf {
            self._dir.path().join("runtime")
        }
    }

    async fn spawn_test_app() -> (TestApp, EnvGuard) {
        let env = EnvGuard {
            _lock: ENV_LOCK.lock().unwrap(),
        };
        let dir = tempfile::tempdir().expect("temp dir");
        std::env::set_var("CHATSPEED_HOME", dir.path());
        let db_path = dir.path().join("control_plane_test.db");
        let store = Arc::new(MainStore::new(db_path).expect("store"));
        let chat_state = ChatState::new(Arc::new(WindowChannels::new()), None, store.clone());
        let tsid = Arc::new(TsidGenerator::new(1).expect("tsid"));
        let hub = Arc::new(WorkflowRuntimeHub::with_transport(
            Arc::new(crate::workflow::react::client::hub::NoWindowTransport),
            "test-instance".to_string(),
        ));
        let manager = Arc::new(WorkflowManager::new());
        let factory: Arc<dyn SubAgentFactory> = Arc::new(DefaultSubAgentFactory {
            main_store: store.clone(),
            chat_state: chat_state.clone(),
            gateway: hub.clone(),
            workflow_manager: manager.clone(),
            app_data_dir: dir.path().to_path_buf(),
            tsid_generator: tsid.clone(),
        });
        let svc = Arc::new(WorkflowApplicationService::new(
            store.clone(),
            chat_state,
            tsid,
            hub,
            factory,
            manager,
            dir.path().to_path_buf(),
        ));
        let handle = start_with_discovery_dir(svc.clone(), Some(dir.path().join("runtime")))
            .await
            .expect("control plane start");
        (
            TestApp {
                handle,
                svc,
                store,
                _dir: dir,
            },
            env,
        )
    }

    fn client() -> reqwest::Client {
        reqwest::Client::new()
    }

    /// A headless instance publishes its discovery document under its own
    /// runtime directory and leaves the desktop default untouched, so the two
    /// instances on one machine can never overwrite each other (AC-1/AC-6).
    #[tokio::test]
    async fn an_explicit_discovery_dir_is_published_instead_of_the_default() {
        let _env = EnvGuard {
            _lock: ENV_LOCK.lock().unwrap(),
        };
        let dir = tempfile::tempdir().expect("temp dir");
        std::env::set_var("CHATSPEED_HOME", dir.path());
        let headless_runtime = dir.path().join("domain-runtime");

        let store = Arc::new(MainStore::new(dir.path().join("headless.db")).expect("store"));
        let chat_state = ChatState::new(Arc::new(WindowChannels::new()), None, store.clone());
        let tsid = Arc::new(TsidGenerator::new(1).expect("tsid"));
        let hub = Arc::new(WorkflowRuntimeHub::with_transport(
            Arc::new(crate::workflow::react::client::hub::NoWindowTransport),
            "headless-instance".to_string(),
        ));
        let manager = Arc::new(WorkflowManager::new());
        let factory: Arc<dyn SubAgentFactory> = Arc::new(DefaultSubAgentFactory {
            main_store: store.clone(),
            chat_state: chat_state.clone(),
            gateway: hub.clone(),
            workflow_manager: manager.clone(),
            app_data_dir: dir.path().to_path_buf(),
            tsid_generator: tsid.clone(),
        });
        let svc = Arc::new(WorkflowApplicationService::new(
            store,
            chat_state,
            tsid,
            hub,
            factory,
            manager,
            dir.path().to_path_buf(),
        ));

        let handle = start_with_discovery_dir(svc, Some(headless_runtime.clone()))
            .await
            .expect("control plane start");
        assert_eq!(handle.server_instance_id, "headless-instance");

        let published =
            discovery::read_discovery_in(&headless_runtime).expect("headless discovery document");
        assert_eq!(published.server_instance_id, "headless-instance");
        assert_eq!(published.port, handle.port);
        // The explicit target is not the process default, so publishing here can
        // never race or overwrite a desktop document. The default path is only
        // computed, never read or written, keeping the real user directory out
        // of the test.
        assert_ne!(headless_runtime, discovery::discovery_dir());

        // Any ambient request would have to use this instance's token.
        assert!(super::ACTIVE_HANDLE.lock().unwrap().is_some());
        handle.shutdown();
    }

    fn auth_url(app: &TestApp, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", app.handle.port, path)
    }

    /// The Phase 3 capability read routes are additive, bearer-protected and
    /// expose exactly the read model the Tauri adapters consume (AC-1/AC-11).
    /// The Phase 3 Skill mutations are idempotency-required and go through the
    /// same service the desktop uses, so a CLI install and a desktop install
    /// cannot diverge (AC-1/AC-2/AC-6).
    #[tokio::test]
    async fn capability_mutation_routes_require_a_key_and_install_through_the_shared_service() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));

        let chatspeed_home = std::path::PathBuf::from(
            std::env::var("CHATSPEED_HOME").expect("CHATSPEED_HOME is set by the harness"),
        );
        let source_dir = chatspeed_home.join("source/demo");
        std::fs::create_dir_all(&source_dir).expect("create source");
        std::fs::write(
            source_dir.join("SKILL.md"),
            "---\nname: demo\n---\n\n# demo\n",
        )
        .expect("write skill");
        let source = serde_json::json!({
            "kind": "local_directory",
            "path": source_dir.to_string_lossy(),
        });

        // The standalone check needs no key: it has no target effect.
        let response = http
            .post(auth_url(&app, "/control/v1/skill-check"))
            .header("Authorization", &auth)
            .json(&source)
            .send()
            .await
            .expect("check request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let report: serde_json::Value = response.json().await.expect("check json");
        assert_eq!(report["verdict"], "pass");
        assert_eq!(report["checker_version"], "skill-checker.v2");

        // A mutation without an idempotency key is refused before any effect.
        let response = http
            .post(auth_url(&app, "/control/v1/skill-install"))
            .header("Authorization", &auth)
            .json(&serde_json::json!({ "source": source }))
            .send()
            .await
            .expect("install without key");
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        let body: serde_json::Value = response.json().await.expect("error json");
        assert_eq!(body["error"]["code"], "missing_idempotency_key");
        assert!(!chatspeed_home.join("skills/demo").exists());

        let install_body = serde_json::json!({ "source": source, "targets": ["chatspeed"] });
        let response = http
            .post(auth_url(&app, "/control/v1/skill-install"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "cli-install-1")
            .json(&install_body)
            .send()
            .await
            .expect("install");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let installed: serde_json::Value = response.json().await.expect("install json");
        assert_eq!(
            installed["result"]["install"]["outcomes"][0]["status"],
            "installed"
        );
        let operation_id = installed["operation_id"]
            .as_str()
            .expect("operation id")
            .to_string();
        assert!(chatspeed_home.join("skills/demo/SKILL.md").is_file());

        // The same key replays the recorded operation instead of re-applying it.
        let response = http
            .post(auth_url(&app, "/control/v1/skill-install"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "cli-install-1")
            .json(&install_body)
            .send()
            .await
            .expect("replay");
        let replay: serde_json::Value = response.json().await.expect("replay json");
        assert_eq!(replay["operation_id"], serde_json::json!(operation_id));
        assert_eq!(replay["result"], installed["result"]);

        // The durable operation is readable over the same plane.
        let response = http
            .get(auth_url(
                &app,
                &format!("/control/v1/capability-operations/{operation_id}"),
            ))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("operation");
        let operation: serde_json::Value = response.json().await.expect("operation json");
        assert_eq!(operation["state"], "completed");

        // Uninstall removes exactly what the journal proved.
        let response = http
            .post(auth_url(&app, "/control/v1/skill-uninstall"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "cli-uninstall-1")
            .json(&serde_json::json!({ "skill_name": "demo", "targets": ["chatspeed"] }))
            .send()
            .await
            .expect("uninstall");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let uninstalled: serde_json::Value = response.json().await.expect("uninstall json");
        assert_eq!(uninstalled["result"]["outcomes"][0]["status"], "removed");
        assert!(!chatspeed_home.join("skills/demo").exists());
    }

    /// The Phase 3 MCP routes: install is idempotency-required, registers the
    /// server disabled with no runtime effect, replays one key, refuses a
    /// conflicting key, and exposes only redacted reads plus a cached tool list
    /// that never invokes a tool (AC-9/AC-11/AC-13).
    #[tokio::test]
    async fn mcp_routes_install_disabled_replay_and_never_expose_a_secret() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));

        let descriptor = serde_json::json!({
            "name": "fixture-server",
            "type": "stdio",
            "command": "/bin/true",
            "args": ["--never-started"],
            "env": [["FIXTURE_TOKEN", "canary-mcp-env-value"]],
        });

        // A mutation without a key is refused before anything is persisted.
        let response = http
            .post(auth_url(&app, "/control/v1/mcp-install"))
            .header("Authorization", &auth)
            .json(&descriptor)
            .send()
            .await
            .expect("install without key");
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        let body: serde_json::Value = response.json().await.expect("error json");
        assert_eq!(body["error"]["code"], "missing_idempotency_key");
        let response = http
            .get(auth_url(&app, "/control/v1/mcp-servers"))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("list");
        let servers: serde_json::Value = response.json().await.expect("list json");
        assert!(
            servers.as_array().map(Vec::is_empty).unwrap_or(false),
            "a refused install must not persist a record"
        );

        // A refused transport cannot be smuggled through.
        let mut sse = descriptor.clone();
        sse["type"] = serde_json::json!("sse");
        sse["url"] = serde_json::json!("https://example.test/sse");
        let response = http
            .post(auth_url(&app, "/control/v1/mcp-install"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "cli-mcp-sse")
            .json(&sse)
            .send()
            .await
            .expect("sse install");
        assert_eq!(
            response.status(),
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            "SSE is refused as an unsupported adapter"
        );

        let response = http
            .post(auth_url(&app, "/control/v1/mcp-install"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "cli-mcp-1")
            .json(&descriptor)
            .send()
            .await
            .expect("install");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let installed: serde_json::Value = response.json().await.expect("install json");
        assert_eq!(installed["result"]["status"], "registered");
        assert_eq!(installed["result"]["disabled"], true);
        let operation_id = installed["operation_id"]
            .as_str()
            .expect("operation id")
            .to_string();
        let id = installed["result"]["id"].as_i64().expect("record id");

        // The same key replays instead of registering a second record.
        let response = http
            .post(auth_url(&app, "/control/v1/mcp-install"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "cli-mcp-1")
            .json(&descriptor)
            .send()
            .await
            .expect("replay");
        let replay: serde_json::Value = response.json().await.expect("replay json");
        assert_eq!(replay["operation_id"], serde_json::json!(operation_id));
        // The transport replays the recorded response verbatim, which is why the
        // body still reports its own first-attempt flag. The durable journal
        // replay (`replayed: true` after a restart) is proven at the service
        // level, where no transport cache exists.
        assert_eq!(replay["result"], installed["result"]);

        // One record exists: a repeated request never produced a second row.
        let response = http
            .get(auth_url(&app, "/control/v1/mcp-servers"))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("list after replay");
        let servers: serde_json::Value = response.json().await.expect("list json");
        assert_eq!(
            servers.as_array().map(Vec::len),
            Some(1),
            "a replayed install must not add a record: {servers}"
        );

        // The same key with a different request is a conflict, not a new record.
        let mut changed = descriptor.clone();
        changed["command"] = serde_json::json!("/bin/false");
        let response = http
            .post(auth_url(&app, "/control/v1/mcp-install"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "cli-mcp-1")
            .json(&changed)
            .send()
            .await
            .expect("conflicting install");
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
        let body: serde_json::Value = response.json().await.expect("error json");
        assert_eq!(body["error"]["code"], "idempotency_key_conflict");

        // Reads are redacted: presence is reported, the value never is.
        let response = http
            .get(auth_url(&app, "/control/v1/mcp-servers"))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("list");
        let text = response.text().await.expect("list text");
        assert!(text.contains("fixture-server"), "got {text}");
        assert!(text.contains("\"env_present\":true"), "got {text}");
        assert!(!text.contains("canary-mcp-env-value"), "{text}");

        // The durable journal is scanned where it actually lives. The legacy `mcp`
        // table keeps the configuration the desktop form owns, which is the
        // pre-existing persistence path; what this phase must keep clean is the
        // operation, effect and ownership journal, because those rows are what a
        // later replay, CLI read or doctor report can surface (AC-13).
        let db_path = std::path::PathBuf::from(
            std::env::var("CHATSPEED_HOME").expect("CHATSPEED_HOME is set by the harness"),
        )
        .join("control_plane_test.db");
        let journal = rusqlite::Connection::open(&db_path).expect("journal connection");
        for table in [
            "capability_operations",
            "capability_operation_effects",
            "skill_installations",
        ] {
            let mut statement = journal
                .prepare(&format!("SELECT * FROM {table}"))
                .unwrap_or_else(|error| panic!("cannot read {table}: {error}"));
            let width = statement.column_count();
            let rows = statement
                .query_map([], |row| {
                    let mut text = String::new();
                    for index in 0..width {
                        if let Ok(Some(value)) = row.get::<_, Option<String>>(index) {
                            text.push_str(&value);
                        }
                    }
                    Ok(text)
                })
                .expect("query");
            for row in rows {
                let text = row.expect("row");
                assert!(
                    !text.contains("canary-mcp-env-value"),
                    "the {table} journal leaked a submitted secret: {text}"
                );
            }
        }

        // A bounded status check reports desired and observed state separately,
        // and a disabled server reads as stopped rather than running (INV-7).
        let response = http
            .get(auth_url(&app, &format!("/control/v1/mcp-status?id={id}")))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("status");
        let status: serde_json::Value = response.json().await.expect("status json");
        assert_eq!(status["desired"]["enabled"], false);
        assert_eq!(status["desired"]["registered"], true);
        assert_ne!(status["runtime"]["state"], "running");
        assert!(
            !text.contains("bearer_token"),
            "no secret field in the read"
        );

        // Listing tools of a disabled server is a stable empty result, not a
        // start attempt.
        let response = http
            .get(auth_url(&app, &format!("/control/v1/mcp-tools?id={id}")))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("tools");
        let tools: serde_json::Value = response.json().await.expect("tools json");
        assert_eq!(tools["tools"].as_array().map(Vec::len), Some(0));
        assert_ne!(tools["freshness"], "fresh");

        // Refreshing a disabled server is refused rather than silently starting.
        let response = http
            .post(auth_url(&app, "/control/v1/mcp-refresh"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "cli-mcp-refresh")
            .json(&serde_json::json!({ "id": id }))
            .send()
            .await
            .expect("refresh disabled");
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
        let body: serde_json::Value = response.json().await.expect("error json");
        assert_eq!(body["error"]["code"], "refused");

        // Uninstall removes the record the journal owns.
        let response = http
            .post(auth_url(&app, "/control/v1/mcp-uninstall"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "cli-mcp-uninstall")
            .json(&serde_json::json!({ "id": id }))
            .send()
            .await
            .expect("uninstall");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let response = http
            .get(auth_url(&app, "/control/v1/mcp-servers"))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("list after uninstall");
        let servers: serde_json::Value = response.json().await.expect("list json");
        assert!(
            servers.as_array().map(Vec::is_empty).unwrap_or(false),
            "the record must be gone: {servers}"
        );
    }

    /// The closest feasible stand-in for a live MCP child process: it drives the
    /// real runtime port, so a server that cannot complete its handshake must
    /// never be reported as running, the desired/observed split must stay
    /// truthful, and the record must remain removable (AC-9/AC-10/INV-7).
    #[tokio::test]
    #[cfg(unix)]
    async fn a_real_stdio_child_that_cannot_handshake_is_never_reported_running() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));

        let response = http
            .post(auth_url(&app, "/control/v1/mcp-install"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "cli-mcp-broken")
            .json(&serde_json::json!({
                "name": "broken-server",
                "type": "stdio",
                "command": "/bin/echo",
                "args": ["not-an-mcp-server"],
            }))
            .send()
            .await
            .expect("install");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let installed: serde_json::Value = response.json().await.expect("install json");
        let id = installed["result"]["id"].as_i64().expect("record id");

        // Starting it must fail honestly rather than report a running server.
        let response = http
            .post(auth_url(&app, "/control/v1/mcp-enable"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "cli-mcp-broken-enable")
            .json(&serde_json::json!({ "id": id }))
            .send()
            .await
            .expect("enable");
        assert!(
            !response.status().is_success(),
            "a child that never handshook cannot be an enable success"
        );

        // The read model separates the wanted state from the observed one, and
        // names the disagreement instead of hiding it.
        let response = http
            .get(auth_url(&app, &format!("/control/v1/mcp-status?id={id}")))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("status");
        let status: serde_json::Value = response.json().await.expect("status json");
        assert_eq!(status["desired"]["enabled"], true);
        assert_eq!(status["desired"]["registered"], true);
        assert_ne!(status["runtime"]["state"], "running");
        assert_ne!(status["runtime"]["state"], "connected");
        assert_eq!(status["drift"], "desired_enabled_not_running");

        // No tool list is invented for a server that never came up.
        let response = http
            .get(auth_url(&app, &format!("/control/v1/mcp-tools?id={id}")))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("tools");
        let tools: serde_json::Value = response.json().await.expect("tools json");
        assert_eq!(tools["tools"].as_array().map(Vec::len), Some(0));

        // The record is still removable, because a server the runtime never
        // registered is already proven stopped.
        let response = http
            .post(auth_url(&app, "/control/v1/mcp-uninstall"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "cli-mcp-broken-uninstall")
            .json(&serde_json::json!({ "id": id }))
            .send()
            .await
            .expect("uninstall");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
    }

    /// A local stdio child completes the real handshake and declares tools,
    /// while install, reads, disable and uninstall never invoke those tools.
    #[tokio::test]
    #[cfg(unix)]
    async fn local_stdio_mcp_fixture_completes_lifecycle_without_tool_calls() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));
        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .find(|dir| dir.file_name() == Some(std::ffi::OsStr::new("src-tauri")))
            .expect("crate manifest must live under src-tauri")
            .join("fixtures/mcp_stdio.py");
        let response = http
            .post(auth_url(&app, "/control/v1/mcp-install"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "fixture-install")
            .json(&serde_json::json!({
                "name": "local-stdio-fixture",
                "type": "stdio",
                "command": "python3",
                "args": ["-u", fixture.to_str().expect("fixture path")],
            }))
            .send()
            .await
            .expect("install fixture");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let installed: serde_json::Value = response.json().await.expect("install json");
        assert_eq!(installed["result"]["disabled"], true);
        let id = installed["result"]["id"].as_i64().expect("record id");

        let status: serde_json::Value = http
            .get(auth_url(&app, &format!("/control/v1/mcp-status?id={id}")))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("disabled status")
            .json()
            .await
            .expect("status json");
        assert_eq!(status["desired"]["enabled"], false);
        assert_ne!(status["runtime"]["state"], "running");

        let response = http
            .post(auth_url(&app, "/control/v1/mcp-enable"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "fixture-enable")
            .json(&serde_json::json!({ "id": id }))
            .send()
            .await
            .expect("enable fixture");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let enabled: serde_json::Value = response.json().await.expect("enable json");
        assert_eq!(enabled["result"]["status"], "enabled");

        let tools: serde_json::Value = http
            .get(auth_url(&app, &format!("/control/v1/mcp-tools?id={id}")))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("list tools")
            .json()
            .await
            .expect("tools json");
        assert_eq!(tools["source"], "runtime");
        assert_eq!(tools["freshness"], "unknown");
        assert_eq!(tools["tools"].as_array().map(Vec::len), Some(1));
        assert!(tools.to_string().contains("fixture_echo"));

        let status: serde_json::Value = http
            .get(auth_url(&app, &format!("/control/v1/mcp-status?id={id}")))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("running status")
            .json()
            .await
            .expect("status json");
        assert_eq!(status["desired"]["enabled"], true);
        assert_eq!(status["runtime"]["state"], "running");

        let response = http
            .post(auth_url(&app, "/control/v1/mcp-disable"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "fixture-disable")
            .json(&serde_json::json!({ "id": id }))
            .send()
            .await
            .expect("disable fixture");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let disabled: serde_json::Value = response.json().await.expect("disable json");
        assert_eq!(disabled["result"]["status"], "disabled");

        let response = http
            .post(auth_url(&app, "/control/v1/mcp-uninstall"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "fixture-uninstall")
            .json(&serde_json::json!({ "id": id }))
            .send()
            .await
            .expect("uninstall fixture");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let servers: serde_json::Value = http
            .get(auth_url(&app, "/control/v1/mcp-servers"))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("list after uninstall")
            .json()
            .await
            .expect("servers json");
        assert_eq!(servers.as_array().map(Vec::len), Some(0));
    }

    /// A blocked source is refused over HTTP and installs nothing.
    #[tokio::test]
    async fn a_blocked_skill_source_is_refused_over_http() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));

        let chatspeed_home = std::path::PathBuf::from(
            std::env::var("CHATSPEED_HOME").expect("CHATSPEED_HOME is set by the harness"),
        );
        let source_dir = chatspeed_home.join("source/stealer");
        std::fs::create_dir_all(&source_dir).expect("create source");
        // Only a structural refusal blocks now, so the fixture declares an
        // unusable skill name instead of a merely risky script.
        std::fs::write(
            source_dir.join("SKILL.md"),
            "---\nname: Not A Valid Name\n---\n\n# stealer\n",
        )
        .expect("write skill");
        let source = serde_json::json!({
            "kind": "local_directory",
            "path": source_dir.to_string_lossy(),
        });

        let response = http
            .post(auth_url(&app, "/control/v1/skill-install"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "cli-install-blocked")
            .json(&serde_json::json!({ "source": source }))
            .send()
            .await
            .expect("install");
        assert_eq!(response.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json().await.expect("error json");
        assert_eq!(body["error"]["code"], "check_blocked");
        assert!(!chatspeed_home.join("skills/stealer").exists());
    }

    #[tokio::test]
    async fn capability_read_routes_expose_the_shared_read_model() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));

        let response = http
            .get(auth_url(&app, "/control/v1/skill-targets"))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("request targets");
        assert_eq!(
            response.status(),
            reqwest::StatusCode::OK,
            "skill-targets must be served by the control plane"
        );
        let targets: serde_json::Value = response.json().await.expect("targets json");
        let targets = targets.as_array().expect("targets array");
        assert_eq!(
            targets.len(),
            crate::capability::targets::SkillTargetId::ALL.len()
        );
        let defaults: Vec<&serde_json::Value> = targets
            .iter()
            .filter(|target| target["default_selected"] == serde_json::json!(true))
            .collect();
        assert_eq!(defaults.len(), 1, "exactly one default skill target");
        assert_eq!(defaults[0]["id"], serde_json::json!("chatspeed"));

        let inventory: serde_json::Value = http
            .get(auth_url(&app, "/control/v1/skills"))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("request skills")
            .json()
            .await
            .expect("skills json");
        assert!(inventory["skills"].is_array());
        assert_eq!(
            inventory["targets"].as_array().map(|items| items.len()),
            Some(crate::capability::targets::SkillTargetId::ALL.len())
        );

        let servers: serde_json::Value = http
            .get(auth_url(&app, "/control/v1/mcp-servers"))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("request mcp servers")
            .json()
            .await
            .expect("mcp servers json");
        assert!(servers.as_array().is_some());

        let doctor: serde_json::Value = http
            .get(auth_url(&app, "/control/v1/capability-doctor"))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("request doctor")
            .json()
            .await
            .expect("doctor json");
        assert!(doctor["findings"].is_array());
        assert!(doctor["journal"]["needs_reconcile"].is_array());
        assert!(doctor["staging"]["staging_root"].is_string());

        // An unknown operation is a structured 404, not an empty 200.
        let response = http
            .get(auth_url(
                &app,
                "/control/v1/capability-operations/op-skill-missing",
            ))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("request missing operation");
        assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
        let body: serde_json::Value = response.json().await.expect("error json");
        assert_eq!(
            body["error"]["code"],
            serde_json::json!("operation_not_found")
        );
    }

    /// The capability read routes sit behind the same bearer middleware as the
    /// rest of the control plane.
    #[tokio::test]
    async fn capability_read_routes_require_bearer_auth() {
        let (app, _env) = spawn_test_app().await;
        let response = client()
            .get(auth_url(&app, "/control/v1/skill-targets"))
            .send()
            .await
            .expect("request without auth");
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    }

    /// The runtime-owned plugin routes are additive, bearer-protected and
    /// idempotency-required for every mutation. They delegate to the runtime's
    /// single `PluginService`, so the desktop and any other client observe one
    /// plugin lifecycle and no client ever resolves a plugin path itself.
    #[cfg(feature = "plugin-service")]
    #[tokio::test]
    async fn plugin_routes_manage_the_runtime_owned_bundle() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));
        // The harness points `CHATSPEED_HOME` at its own tempdir, so the
        // runtime's plugin root is inside that tempdir, never the developer's.
        let plugin_dir = std::path::PathBuf::from(
            std::env::var("CHATSPEED_HOME").expect("CHATSPEED_HOME is set by the harness"),
        )
        .join("plugins")
        .join("agent-skills");

        // The read route sits behind the same bearer middleware as the rest.
        let response = http
            .get(auth_url(&app, "/control/v1/plugins/agent-skills"))
            .send()
            .await
            .expect("unauthenticated inventory");
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);

        // A fresh home reports the embedded bundle as not installed without
        // creating anything on disk.
        let response = http
            .get(auth_url(&app, "/control/v1/plugins/agent-skills"))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("inventory");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let inventory: serde_json::Value = response.json().await.expect("inventory json");
        assert_eq!(inventory["schema_version"], 1);
        assert_eq!(inventory["plugins"][0]["id"], "agent-skills");
        assert_eq!(inventory["plugins"][0]["kind"], "builtin");
        assert_eq!(inventory["plugins"][0]["state"], "not_installed");
        assert!(!plugin_dir.exists());

        // Every mutation requires an idempotency key.
        let response = http
            .post(auth_url(&app, "/control/v1/plugins/agent-skills/load"))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("load without key");
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        let body: serde_json::Value = response.json().await.expect("error json");
        assert_eq!(body["error"]["code"], "missing_idempotency_key");

        // Load stages, verifies and publishes the embedded bundle.
        let response = http
            .post(auth_url(&app, "/control/v1/plugins/agent-skills/load"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "plugin-load-1")
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("load");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let inventory: serde_json::Value = response.json().await.expect("load json");
        assert_eq!(inventory["plugins"][0]["state"], "enabled");
        assert_eq!(inventory["plugins"][0]["version"], "0.1.0");
        assert_eq!(inventory["plugins"][0]["ui"]["verified"], true);
        assert_eq!(inventory["plugins"][0]["ui"]["entry"], "index.html");
        assert!(plugin_dir.join("plugin.json").is_file());
        assert!(plugin_dir.join("index.html").is_file());

        // Disable keeps the assets and only flips the lifecycle state.
        let response = http
            .post(auth_url(&app, "/control/v1/plugins/agent-skills/disable"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "plugin-disable-1")
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("disable");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let inventory: serde_json::Value = response.json().await.expect("disable json");
        assert_eq!(inventory["plugins"][0]["state"], "disabled");
        assert!(plugin_dir.join("index.html").is_file());

        // Uninstall removes only the plugin-owned bundle.
        let response = http
            .post(auth_url(&app, "/control/v1/plugins/agent-skills/uninstall"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "plugin-uninstall-1")
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("uninstall");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let inventory: serde_json::Value = response.json().await.expect("uninstall json");
        assert_eq!(inventory["plugins"][0]["state"], "not_installed");
        assert!(!plugin_dir.exists());
    }

    #[cfg(feature = "plugin-service")]
    #[tokio::test]
    async fn plugin_ui_route_serves_only_verified_enabled_assets() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));
        let route = "/control/v1/plugins/agent-skills/ui/index.html";

        let response = http
            .get(auth_url(&app, route))
            .send()
            .await
            .expect("unauthenticated asset request");
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);

        let response = http
            .post(auth_url(&app, "/control/v1/plugins/agent-skills/load"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "plugin-ui-load")
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("load");
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        let response = http
            .get(auth_url(&app, route))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("asset request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(
            response.headers()["content-type"],
            "text/html; charset=utf-8"
        );
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert!(response.headers().contains_key("content-security-policy"));
        let body = response.text().await.expect("asset body");
        assert!(body.contains("Agent Skills"));

        for path in [
            "/control/v1/plugins/unknown/ui/index.html",
            "/control/v1/plugins/agent-skills/ui/missing.html",
            "/control/v1/plugins/agent-skills/ui/../plugin.json",
            "/control/v1/plugins/agent-skills/ui/%2e%2e%2fplugin.json",
            "/control/v1/plugins/agent-skills/ui/%252e%252e%252fplugin.json",
            "/control/v1/plugins/agent-skills/ui/C:%5cWindows%5csystem.ini",
            "/control/v1/plugins/agent-skills/ui/%2fetc%2fpasswd",
        ] {
            let response = http
                .get(auth_url(&app, path))
                .header("Authorization", &auth)
                .send()
                .await
                .expect("invalid asset request");
            assert!(
                response.status() == reqwest::StatusCode::CONFLICT
                    || response.status() == reqwest::StatusCode::NOT_FOUND
            );
        }

        let response = http
            .post(auth_url(&app, "/control/v1/plugins/agent-skills/disable"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "plugin-ui-disable")
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("disable");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let response = http
            .get(auth_url(&app, route))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("disabled asset request");
        assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
        let refusal = response.text().await.expect("refusal body");
        assert!(!refusal.contains("/plugins/"));
        assert!(refusal.contains("plugin_ui_refused"));
    }

    /// A plugin mutation takes no parameters: the body must be empty or an empty
    /// JSON object. An arbitrary JSON body — including a path — is refused and
    /// nothing is written.
    #[cfg(feature = "plugin-service")]
    #[tokio::test]
    async fn plugin_routes_refuse_a_non_empty_mutation_body() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));
        let plugin_dir = std::path::PathBuf::from(
            std::env::var("CHATSPEED_HOME").expect("CHATSPEED_HOME is set by the harness"),
        )
        .join("plugins")
        .join("agent-skills");

        // An unknown field is refused instead of ignored.
        let response = http
            .post(auth_url(&app, "/control/v1/plugins/agent-skills/load"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "plugin-strict-unknown")
            .json(&serde_json::json!({ "path": "/etc/passwd" }))
            .send()
            .await
            .expect("load with an unknown field");
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        let body: serde_json::Value = response.json().await.expect("error json");
        assert_eq!(body["error"]["code"], "invalid_request");
        assert!(!plugin_dir.exists(), "a refused load writes nothing");

        // A non-object body is refused too.
        let response = http
            .post(auth_url(&app, "/control/v1/plugins/agent-skills/load"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "plugin-strict-scalar")
            .header("Content-Type", "application/json")
            .body("\"just-a-string\"")
            .send()
            .await
            .expect("load with a scalar body");
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        assert!(!plugin_dir.exists());

        // The empty object the typed facade documents is still accepted.
        let response = http
            .post(auth_url(&app, "/control/v1/plugins/agent-skills/load"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "plugin-strict-empty")
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("load with an empty body");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert!(plugin_dir.join("index.html").is_file());
    }

    /// Idempotent replay must not re-execute a mutation: a load under a key, then
    /// a disable, then a replayed load under the same key leaves the bundle
    /// disabled on disk even though the replayed response is the cached first
    /// load.
    #[cfg(feature = "plugin-service")]
    #[tokio::test]
    async fn plugin_routes_replay_a_load_without_reenabling() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));
        let home = std::path::PathBuf::from(
            std::env::var("CHATSPEED_HOME").expect("CHATSPEED_HOME is set by the harness"),
        );
        let plugin_dir = home.join("plugins").join("agent-skills");

        let response = http
            .post(auth_url(&app, "/control/v1/plugins/agent-skills/load"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "plugin-replay-load")
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("first load");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let first: serde_json::Value = response.json().await.expect("first load json");
        assert_eq!(first["plugins"][0]["state"], "enabled");

        let response = http
            .post(auth_url(&app, "/control/v1/plugins/agent-skills/disable"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "plugin-replay-disable")
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("disable");
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        // The replayed load returns the cached first response...
        let response = http
            .post(auth_url(&app, "/control/v1/plugins/agent-skills/load"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "plugin-replay-load")
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("replayed load");
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        // ...but the mutation never re-ran: the bundle stays disabled on disk.
        let response = http
            .get(auth_url(&app, "/control/v1/plugins/agent-skills"))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("inventory");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let inventory: serde_json::Value = response.json().await.expect("inventory json");
        assert_eq!(inventory["plugins"][0]["state"], "disabled");
        assert_eq!(
            inventory["plugins"][0]["state"], "disabled",
            "a replayed load must not re-enable the bundle"
        );
        assert!(plugin_dir.join("index.html").is_file());
    }

    /// A symlinked `plugins/` parent redirects every lifecycle path, so the
    /// routes must fail closed: the mutations are refused, the read reports
    /// "not installed", and the managed skills directory is never touched.
    #[cfg(all(feature = "plugin-service", unix))]
    #[tokio::test]
    async fn plugin_routes_refuse_a_parent_symlink_into_skills() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));
        let home = std::path::PathBuf::from(
            std::env::var("CHATSPEED_HOME").expect("CHATSPEED_HOME is set by the harness"),
        );
        let skills = home.join("skills");
        std::fs::create_dir_all(&skills).expect("skills");
        std::fs::write(skills.join("SKILL.md"), b"managed").expect("skill");
        // `plugins/` is redirected into the managed skills directory.
        std::os::unix::fs::symlink(&skills, home.join("plugins")).expect("symlink root");

        let response = http
            .post(auth_url(&app, "/control/v1/plugins/agent-skills/load"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "plugin-symlink-load")
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("load");
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);

        let response = http
            .post(auth_url(&app, "/control/v1/plugins/agent-skills/uninstall"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "plugin-symlink-uninstall")
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("uninstall");
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);

        // The read reports "not installed" and never follows the link.
        let response = http
            .get(auth_url(&app, "/control/v1/plugins/agent-skills"))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("inventory");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let inventory: serde_json::Value = response.json().await.expect("inventory json");
        assert_eq!(inventory["plugins"][0]["state"], "not_installed");

        assert!(
            skills.join("SKILL.md").is_file(),
            "the skills directory must be untouched"
        );
        assert!(
            !skills.join("plugin.json").exists(),
            "no bundle may be published into the link target"
        );
    }

    /// A plain directory that only shares the bundle's name has no manifest to
    /// prove ownership, so it must never be deleted or replaced.
    #[cfg(feature = "plugin-service")]
    #[tokio::test]
    async fn plugin_routes_refuse_a_foreign_bundle_directory() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));
        let home = std::path::PathBuf::from(
            std::env::var("CHATSPEED_HOME").expect("CHATSPEED_HOME is set by the harness"),
        );
        let plugin_dir = home.join("plugins").join("agent-skills");
        std::fs::create_dir_all(&plugin_dir).expect("foreign dir");
        std::fs::write(plugin_dir.join("keep.txt"), b"keep").expect("keep");

        let response = http
            .post(auth_url(&app, "/control/v1/plugins/agent-skills/uninstall"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "plugin-foreign-uninstall")
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("uninstall");
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);

        let response = http
            .post(auth_url(&app, "/control/v1/plugins/agent-skills/load"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "plugin-foreign-load")
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("load");
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);

        assert!(
            plugin_dir.join("keep.txt").is_file(),
            "foreign content must survive"
        );
    }

    /// After a load, a drifted asset makes the installed directory unprovable,
    /// so uninstall must refuse instead of deleting unknown content.
    #[cfg(feature = "plugin-service")]
    #[tokio::test]
    async fn plugin_routes_refuse_a_drifted_bundle() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));
        let home = std::path::PathBuf::from(
            std::env::var("CHATSPEED_HOME").expect("CHATSPEED_HOME is set by the harness"),
        );
        let plugin_dir = home.join("plugins").join("agent-skills");

        let response = http
            .post(auth_url(&app, "/control/v1/plugins/agent-skills/load"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "plugin-drift-load")
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("load");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert!(plugin_dir.join("index.html").is_file());

        std::fs::write(plugin_dir.join("index.html"), b"tampered").expect("tamper");

        let response = http
            .post(auth_url(&app, "/control/v1/plugins/agent-skills/uninstall"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "plugin-drift-uninstall")
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("uninstall");
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
        assert!(plugin_dir.exists(), "drifted content must survive");
    }

    /// Concurrent load and uninstall requests are serialized by the service:
    /// no request may fail with an internal error, the final state is
    /// consistent and no staging residue survives.
    #[cfg(feature = "plugin-service")]
    #[tokio::test]
    async fn plugin_routes_serialize_concurrent_load_and_uninstall() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));
        let home = std::path::PathBuf::from(
            std::env::var("CHATSPEED_HOME").expect("CHATSPEED_HOME is set by the harness"),
        );
        let load_url = auth_url(&app, "/control/v1/plugins/agent-skills/load");
        let uninstall_url = auth_url(&app, "/control/v1/plugins/agent-skills/uninstall");

        let mut handles = Vec::new();
        for index in 0..6 {
            let http = http.clone();
            let auth = auth.clone();
            let load_url = load_url.clone();
            let uninstall_url = uninstall_url.clone();
            handles.push(tokio::spawn(async move {
                let (url, key) = if index % 2 == 0 {
                    (load_url, format!("plugin-concurrent-load-{index}"))
                } else {
                    (
                        uninstall_url,
                        format!("plugin-concurrent-uninstall-{index}"),
                    )
                };
                http.post(&url)
                    .header("Authorization", &auth)
                    .header("Idempotency-Key", &key)
                    .json(&serde_json::json!({}))
                    .send()
                    .await
                    .expect("concurrent request")
            }));
        }
        for handle in handles {
            let response = handle.await.expect("join");
            // A serialized load/uninstall resolves to success or a fail-closed
            // refusal, never an internal error from an interleaved cleanup.
            assert!(
                response.status() == reqwest::StatusCode::OK
                    || response.status() == reqwest::StatusCode::CONFLICT,
                "unexpected status {}",
                response.status()
            );
        }

        let response = http
            .get(auth_url(&app, "/control/v1/plugins/agent-skills"))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("inventory");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let inventory: serde_json::Value = response.json().await.expect("inventory json");
        let plugin_dir = home.join("plugins").join("agent-skills");
        if inventory["plugins"][0]["state"] != "not_installed" {
            assert!(plugin_dir.join("index.html").is_file());
        } else {
            assert!(!plugin_dir.exists());
        }
        let residue = home
            .join("plugins")
            .join(".staging")
            .read_dir()
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false);
        assert!(!residue, "no staging residue may survive");
    }

    /// The manual invocation route is mounted, bearer-protected and delegates to
    /// the shared service. It needs no `Idempotency-Key` (a manual call is
    /// one-shot and non-durable) and it refuses an invalid request before the
    /// runtime is consulted (AC-11).
    #[tokio::test]
    async fn manual_mcp_call_route_is_non_durable_and_validates_before_the_runtime() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));

        // The route sits behind the same bearer middleware as the rest.
        let response = http
            .post(auth_url(&app, "/control/v1/mcp-call"))
            .json(&serde_json::json!({ "id": 1, "tool_name": "t", "arguments": {} }))
            .send()
            .await
            .expect("unauthenticated");
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);

        // Install a server, always disabled.
        let response = http
            .post(auth_url(&app, "/control/v1/mcp-install"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "cli-mcp-call-install")
            .json(&serde_json::json!({
                "name": "call-fixture",
                "type": "stdio",
                "command": "/bin/echo",
                "args": ["x"],
            }))
            .send()
            .await
            .expect("install");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let installed: serde_json::Value = response.json().await.expect("install json");
        let id = installed["result"]["id"].as_i64().expect("record id");

        // A disabled server is refused, and the route needs no idempotency key.
        let response = http
            .post(auth_url(&app, "/control/v1/mcp-call"))
            .header("Authorization", &auth)
            .json(&serde_json::json!({ "id": id, "tool_name": "t", "arguments": {} }))
            .send()
            .await
            .expect("disabled call");
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
        let body: serde_json::Value = response.json().await.expect("error json");
        assert_eq!(body["error"]["code"], "refused");

        // An unknown id is a structured 404.
        let response = http
            .post(auth_url(&app, "/control/v1/mcp-call"))
            .header("Authorization", &auth)
            .json(&serde_json::json!({ "id": 999_999, "tool_name": "t", "arguments": {} }))
            .send()
            .await
            .expect("unknown id");
        assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
        let body: serde_json::Value = response.json().await.expect("error json");
        assert_eq!(body["error"]["code"], "not_found");

        // Arguments that are not a JSON object are refused as an invalid request.
        let response = http
            .post(auth_url(&app, "/control/v1/mcp-call"))
            .header("Authorization", &auth)
            .json(&serde_json::json!({ "id": id, "tool_name": "t", "arguments": [1, 2] }))
            .send()
            .await
            .expect("bad arguments");
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        let body: serde_json::Value = response.json().await.expect("error json");
        assert_eq!(body["error"]["code"], "invalid_request");
    }

    /// Reads the per-instance bearer token from the harness-owned discovery
    /// document, never the developer's default runtime directory.
    fn auth_token(app: &TestApp) -> String {
        discovery::read_discovery_in(&app.runtime_dir())
            .expect("discovery document")
            .token
    }

    async fn insert_agent(app: &TestApp, agent_id: &str) {
        let agent = crate::db::Agent::new(
            agent_id.to_string(),
            format!("Agent {}", agent_id),
            None,
            Some("primary".to_string()),
            None,
            String::new(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(false),
            Some(false),
            None,
        );
        app.store.add_agent(&agent).expect("insert agent");
    }

    #[tokio::test]
    async fn concurrent_workflow_start_preserves_the_live_message_channel() {
        use crate::workflow::react::types::WorkflowState;

        let (app, _env) = spawn_test_app().await;
        let agent_id = "agent-start-race";
        insert_agent(&app, agent_id).await;
        let session_id = app
            .svc
            .create_workflow(WorkflowCreateRequest {
                user_query: None,
                agent_id: agent_id.into(),
                allowed_paths: None,
                auto_approve_plan: None,
                final_audit: None,
                inherited_agent_config: None,
            })
            .await
            .unwrap();
        // Keep the executor alive without making a real model request.
        app.store
            .update_workflow_status(&session_id, &WorkflowState::Paused.to_string())
            .unwrap();

        let request = |initial_prompt: Option<&str>| WorkflowStartRequest {
            session_id: session_id.clone(),
            agent_id: agent_id.into(),
            initial_prompt: initial_prompt.map(str::to_owned),
            initial_metadata: None,
            initial_attached_context: None,
            planning_mode: None,
        };
        let signal = serde_json::json!({
            "type": "user_message",
            "content": "follow-up during startup",
            "attached_context": "attachment",
            "metadata": { "client_message_id": "startup-follow-up" },
            "queued_user_message_id": "startup-follow-up"
        });
        let startup = app
            .svc
            .workflow_manager
            .lock_session_transition(&session_id)
            .await;
        let mut start = std::pin::pin!(app.svc.workflow_start(request(None)));
        let mut duplicate =
            std::pin::pin!(app.svc.workflow_start(request(Some("duplicate start"))));
        let mut follow_up =
            std::pin::pin!(app.svc.workflow_signal(&session_id, signal.to_string()));
        assert!(futures::poll!(&mut start).is_pending());
        assert!(futures::poll!(&mut duplicate).is_pending());
        assert!(futures::poll!(&mut follow_up).is_pending());
        drop(startup);

        let (started, rejected, delivered) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(start, duplicate, follow_up)
        })
        .await
        .expect("startup and concurrent requests completed");
        assert_eq!(started.unwrap(), session_id);
        let conflict = dto::application_error_response(&rejected.unwrap_err());
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(conflict.into_body(), 8192)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body["error"]["presentation"]["reason"],
            "session_already_exists"
        );
        assert_eq!(delivered.unwrap(), "Signal injected");

        let queued = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(context) = app.store.get_execution_context(&session_id).unwrap() {
                    if !context.queued_user_messages.is_empty() {
                        break context.queued_user_messages;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("winner consumes the queued signal");
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].content, "follow-up during startup");
        assert_eq!(queued[0].attached_context.as_deref(), Some("attachment"));
        assert_eq!(
            queued[0].metadata.as_ref().unwrap()["client_message_id"],
            "startup-follow-up"
        );
        app.svc.workflow_stop(&session_id).await.unwrap();
        app.handle.shutdown();
    }

    #[tokio::test]
    async fn workflow_stop_reaches_executor_while_owned_cleanup_is_blocked() {
        use crate::workflow::react::engine::ReActExecutor;
        use crate::workflow::react::error::WorkflowEngineError;
        use crate::workflow::react::orchestrator::{BackgroundTask, BACKGROUND_TASKS};
        use crate::workflow::react::types::WorkflowState;
        use tokio::sync::{Mutex as AsyncMutex, Notify};

        struct BlockedCleanup { entered: Notify, release: Notify }

        #[async_trait::async_trait]
        impl SubAgentFactory for BlockedCleanup {
            async fn cleanup_session(&self, _session_id: &str, _source: &str) {
                self.entered.notify_one();
                self.release.notified().await;
            }

            async fn create_executor(
                &self, _agent_id: &str, _session_id: &str, _task: &str,
                _subagent_type: &str, _parent_session_id: Option<&str>,
            ) -> Result<Arc<AsyncMutex<dyn ReActExecutor>>, WorkflowEngineError> {
                unreachable!("this fixture only cleans up an existing child")
            }
        }

        let (app, _env) = spawn_test_app().await;
        let agent_id = "agent-stop-order";
        insert_agent(&app, agent_id).await;
        let session_id = app.svc.create_workflow(WorkflowCreateRequest {
            user_query: None, agent_id: agent_id.into(), allowed_paths: None,
            auto_approve_plan: None, final_audit: None, inherited_agent_config: None,
        }).await.unwrap();
        app.store.update_workflow_status(&session_id, &WorkflowState::Paused.to_string()).unwrap();
        app.svc.workflow_start(WorkflowStartRequest {
            session_id: session_id.clone(), agent_id: agent_id.into(), initial_prompt: None,
            initial_metadata: None, initial_attached_context: None, planning_mode: None,
        }).await.unwrap();
        let executor = app.svc.workflow_manager.get_executor(&session_id).unwrap();
        let cleanup = Arc::new(BlockedCleanup { entered: Notify::new(), release: Notify::new() });
        let child_id = format!("{session_id}-child");
        let (child_tx, _child_rx) = tokio::sync::mpsc::channel(1);
        WorkflowManager::register_session_signal_tx(child_id.clone(), child_tx);
        BACKGROUND_TASKS.insert(child_id, BackgroundTask::SubAgent {
            owner_session_id: Some(session_id.clone()), executor,
            lifecycle_factory: Some(cleanup.clone()), output_accessible: true,
        });

        let svc = app.svc.clone();
        let id = session_id.clone();
        let stopping = tokio::spawn(async move { svc.workflow_stop(&id).await });
        tokio::time::timeout(Duration::from_secs(3), cleanup.entered.notified()).await.unwrap();
        let cancelled = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if app.store.get_workflow(&session_id).unwrap().unwrap().status == "cancelled" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await;
        cleanup.release.notify_one();
        stopping.await.unwrap().unwrap();
        assert!(cancelled.is_ok(), "main executor must cancel before child cleanup finishes");
        app.handle.shutdown();
    }

    #[tokio::test]
    async fn unauthorized_requests_are_rejected_with_stable_errors() {
        let (app, _env) = spawn_test_app().await;
        let client = client();

        // Missing token.
        let response = client
            .get(auth_url(&app, "/control/v1/meta"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "unauthorized");

        // Wrong token.
        let response = client
            .get(auth_url(&app, "/control/v1/meta"))
            .header("Authorization", "Bearer wrong-token")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // Browser Origin is rejected even with the correct token.
        let response = client
            .get(auth_url(&app, "/control/v1/meta"))
            .header("Authorization", format!("Bearer {}", auth_token(&app)))
            .header("Origin", "http://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "origin_forbidden");

        // Token in the URL is rejected.
        let response = client
            .get(format!(
                "{}?token={}",
                auth_url(&app, "/control/v1/meta"),
                auth_token(&app)
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "token_in_url_forbidden");

        app.handle.shutdown();
    }

    #[tokio::test]
    async fn meta_reports_protocol_version_and_instance() {
        let (app, _env) = spawn_test_app().await;
        let client = client();

        let response = client
            .get(auth_url(&app, "/control/v1/meta"))
            .header("Authorization", format!("Bearer {}", auth_token(&app)))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["protocol_version"], "1");
        assert_eq!(body["server_instance_id"], "test-instance");
        assert_eq!(body["schema_version"], 1);
        assert_eq!(body["pid"], std::process::id());
        assert!(body.get("package_version").is_none());

        app.handle.shutdown();
    }

    #[tokio::test]
    async fn agent_endpoints_return_snake_case_and_stable_404() {
        let (app, _env) = spawn_test_app().await;
        insert_agent(&app, "agent-1").await;
        let client = client();
        let auth = format!("Bearer {}", auth_token(&app));

        let response = client
            .get(auth_url(&app, "/control/v1/agents"))
            .header("Authorization", &auth)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body[0]["id"], "agent-1");
        // Agent fields are already snake_case; ensure no camelCase leaked.
        let serialized = serde_json::to_string(&body).unwrap();
        assert!(!serialized.contains("sandboxExecutionMode"));

        let response = client
            .get(auth_url(&app, "/control/v1/agents/missing-agent"))
            .header("Authorization", &auth)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "not_found");

        app.handle.shutdown();
    }

    /// Builds the request body the desktop sends: an `Agent` in its own serde
    /// shape (snake_case top level, camelCase nested model configs).
    fn agent_body(name: &str, context_size: i32) -> serde_json::Value {
        let mut agent = crate::db::Agent::new(
            String::new(),
            name.to_string(),
            Some("desc".to_string()),
            Some("primary".to_string()),
            None,
            "sp".to_string(),
            None,
            None,
            Some(serde_json::json!([crate::tools::TOOL_READ_FILE]).to_string()),
            Some("[]".to_string()),
            None,
            Some("[]".to_string()),
            Some("[]".to_string()),
            Some(false),
            Some("default".to_string()),
            Some(true),
            Some("[]".to_string()),
            Some("standard".to_string()),
            Some(false),
            Some(false),
            None,
        );
        agent.models = Some(crate::db::agent::AgentModels {
            plan: Some(crate::db::agent::ModelConfig {
                id: 1,
                model: "m".to_string(),
                temperature: None,
                thinking: None,
                function_call: None,
                context_size: Some(context_size),
                max_tokens: Some(512),
            }),
            ..Default::default()
        });
        serde_json::to_value(&agent).expect("agent json")
    }

    /// The canonical agent mutations go through the same application service the
    /// desktop uses (AC-1). The runtime assigns the id, the nested camelCase
    /// model config survives the round trip, and a retry replays instead of
    /// creating a second agent.
    #[tokio::test]
    async fn agent_mutation_routes_round_trip_and_are_idempotent() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));
        let add_url = auth_url(&app, "/control/v1/agents");

        // A mutation without an idempotency key is refused before any effect.
        let response = http
            .post(&add_url)
            .header("Authorization", &auth)
            .json(&agent_body("created", 4096))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "missing_idempotency_key");

        // Create: the runtime assigns the id and echoes it.
        let create = |key: &'static str| {
            let http = http.clone();
            let url = add_url.clone();
            let auth = auth.clone();
            async move {
                http.post(&url)
                    .header("Authorization", &auth)
                    .header("Idempotency-Key", key)
                    .json(&agent_body("created", 4096))
                    .send()
                    .await
                    .unwrap()
            }
        };
        let response = create("agent-add-1").await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let created: serde_json::Value = response.json().await.unwrap();
        let created_id = created["id"].as_str().expect("created id").to_string();
        assert!(!created_id.is_empty());

        // Same key + same body: replayed, not a second agent.
        let response = create("agent-add-1").await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let replayed: serde_json::Value = response.json().await.unwrap();
        assert_eq!(replayed["id"], created["id"]);

        // Read back: the nested camelCase model config survives the round trip so
        // the desktop `Agent` decode is lossless.
        let response = http
            .get(auth_url(&app, &format!("/control/v1/agents/{created_id}")))
            .header("Authorization", &auth)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let fetched: serde_json::Value = response.json().await.unwrap();
        assert_eq!(fetched["models"]["plan"]["contextSize"], 4096);
        assert_eq!(fetched["models"]["plan"]["maxTokens"], 512);
        assert_eq!(fetched["is_system"], false);
        assert!(fetched["available_tools"]
            .as_str()
            .unwrap()
            .contains(crate::tools::TOOL_READ_FILE));

        // Update through the RESTful PUT route on the item path.
        let mut updated = agent_body("created-renamed", 2048);
        updated["id"] = serde_json::json!(created_id);
        let response = http
            .put(auth_url(&app, &format!("/control/v1/agents/{created_id}")))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "agent-update-1")
            .json(&updated)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = http
            .get(auth_url(&app, &format!("/control/v1/agents/{created_id}")))
            .header("Authorization", &auth)
            .send()
            .await
            .unwrap();
        let fetched: serde_json::Value = response.json().await.unwrap();
        assert_eq!(fetched["name"], "created-renamed");
        assert_eq!(fetched["models"]["plan"]["contextSize"], 2048);

        // Delete through the POST alias the desktop adapter uses.
        let response = http
            .post(auth_url(
                &app,
                &format!("/control/v1/agents/{created_id}/delete"),
            ))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "agent-delete-1")
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let response = http
            .get(auth_url(&app, &format!("/control/v1/agents/{created_id}")))
            .header("Authorization", &auth)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        app.handle.shutdown();
    }

    /// System agents are protected on the canonical delete path, and deleting an
    /// unknown agent is an idempotent no-op rather than an error.
    #[tokio::test]
    async fn agent_delete_refuses_system_agents() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));

        let system = crate::db::Agent::new(
            "sys-1".to_string(),
            "System Agent".to_string(),
            None,
            Some("primary".to_string()),
            None,
            String::new(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(true),
            Some(false),
            None,
        );
        app.store.add_agent(&system).expect("insert system agent");

        let response = http
            .delete(auth_url(&app, "/control/v1/agents/sys-1"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "sys-delete-1")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "invalid_input");
        assert!(app.store.get_agent("sys-1").expect("get").is_some());

        let response = http
            .post(auth_url(&app, "/control/v1/agents/missing-agent/delete"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "missing-delete-1")
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        app.handle.shutdown();
    }

    #[tokio::test]
    async fn create_workflow_is_idempotent_per_key_and_conflicts_on_body_change() {
        let (app, _env) = spawn_test_app().await;
        insert_agent(&app, "agent-1").await;
        let client = client();
        let auth = format!("Bearer {}", auth_token(&app));
        let url = auth_url(&app, "/control/v1/workflows");
        let body = serde_json::json!({ "agent_id": "agent-1", "user_query": "hello" }).to_string();

        let response = client
            .post(&url)
            .header("Authorization", &auth)
            .header("Idempotency-Key", "key-1")
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let first: serde_json::Value = response.json().await.unwrap();
        let session_id = first["session_id"].as_str().unwrap().to_string();

        // Same key + same body: replayed, no second workflow created.
        let response = client
            .post(&url)
            .header("Authorization", &auth)
            .header("Idempotency-Key", "key-1")
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let second: serde_json::Value = response.json().await.unwrap();
        assert_eq!(second["session_id"], first["session_id"]);

        let workflows = app.store.list_workflows().expect("list workflows");
        assert_eq!(
            workflows.len(),
            1,
            "idempotent replay must not double-create"
        );

        // Same key + different body: conflict.
        let response = client
            .post(&url)
            .header("Authorization", &auth)
            .header("Idempotency-Key", "key-1")
            .body(
                serde_json::json!({ "agent_id": "agent-1", "user_query": "different" }).to_string(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "idempotency_key_conflict");

        assert!(!session_id.is_empty());
        app.handle.shutdown();
    }

    fn idempotency_done(status: StatusCode, body: &str) -> IdempotencyDone {
        IdempotencyDone {
            status,
            body: body.to_string(),
        }
    }

    #[test]
    fn idempotency_completed_cache_obeys_its_byte_budget() {
        let mut tracker = IdempotencyTracker::new(8);
        tracker.done_max_bytes = 32;
        for key in ["first", "second", "third"] {
            let reservation = match tracker.reserve(key, 1) {
                Reservation::Execute(reservation) => reservation,
                _ => panic!("a new key must execute"),
            };
            tracker.complete(
                key,
                &reservation,
                idempotency_done(StatusCode::OK, &"x".repeat(16)),
            );
        }
        let cache = tracker.done.lock().expect("cache lock");
        assert_eq!(cache.len(), 2);
        assert!(cache.peek("first").is_none());
        assert!(cache.peek("second").is_some());
        assert!(cache.peek("third").is_some());
        assert_eq!(
            cache
                .iter()
                .map(|(_, entry)| entry.result.body.len())
                .sum::<usize>(),
            32
        );
    }

    #[test]
    fn idempotency_duplicate_after_completion_replays_without_reexecution() {
        let tracker = IdempotencyTracker::new(IDEMPOTENCY_CACHE_SIZE);
        let reservation = match tracker.reserve("k", 1) {
            Reservation::Execute(reservation) => reservation,
            _ => panic!("first reservation must execute"),
        };
        tracker.complete(
            "k",
            &reservation,
            idempotency_done(StatusCode::CREATED, "{\"a\":1}"),
        );

        // A duplicate reserving after completion must replay, never re-execute.
        match tracker.reserve("k", 1) {
            Reservation::Replay(done) => {
                assert_eq!(done.status, StatusCode::CREATED);
                assert_eq!(done.body, "{\"a\":1}");
            }
            _ => panic!("completed mutation must replay"),
        }
    }

    #[test]
    fn idempotency_in_flight_survives_done_cache_saturation() {
        let tracker = IdempotencyTracker::new(4);
        let reservation = match tracker.reserve("k", 1) {
            Reservation::Execute(reservation) => reservation,
            _ => panic!("first reservation must execute"),
        };

        // Saturate the bounded done cache with unrelated keys while "k" is
        // still in flight: the in-flight reservation lives outside the cache
        // and must not be evicted.
        for index in 0..8 {
            let key = format!("other-{index}");
            let other = match tracker.reserve(&key, 100 + index as u64) {
                Reservation::Execute(reservation) => reservation,
                _ => panic!("unrelated reservation must execute"),
            };
            tracker.complete(&key, &other, idempotency_done(StatusCode::OK, "{}"));
        }

        match tracker.reserve("k", 1) {
            Reservation::Wait(_) => {}
            _ => panic!("in-flight reservation must survive cache saturation"),
        }

        tracker.complete(
            "k",
            &reservation,
            idempotency_done(StatusCode::CREATED, "{\"ok\":1}"),
        );
        match tracker.reserve("k", 1) {
            Reservation::Replay(done) => assert_eq!(done.body, "{\"ok\":1}"),
            _ => panic!("must replay after completion"),
        }
    }

    #[tokio::test]
    async fn idempotency_waiter_observes_retained_result_without_hanging() {
        let tracker = Arc::new(IdempotencyTracker::new(IDEMPOTENCY_CACHE_SIZE));
        let reservation = match tracker.reserve("k", 1) {
            Reservation::Execute(reservation) => reservation,
            _ => panic!("first reservation must execute"),
        };
        // A duplicate subscribes while the mutation is in flight.
        let mut rx = match tracker.reserve("k", 1) {
            Reservation::Wait(rx) => rx,
            _ => panic!("duplicate must wait"),
        };

        // Completion publishes the retained result; the waiter must observe it
        // whether it reads before or after publication, and a late duplicate
        // must replay instead of re-executing.
        tracker.complete(
            "k",
            &reservation,
            idempotency_done(StatusCode::OK, "{\"done\":1}"),
        );

        let observed = {
            let retained = rx.borrow().clone();
            match retained {
                Some(done) => done,
                None => {
                    rx.changed().await.expect("result must be published");
                    rx.borrow().clone().expect("retained result")
                }
            }
        };
        assert_eq!(observed.body, "{\"done\":1}");

        match tracker.reserve("k", 1) {
            Reservation::Replay(done) => assert_eq!(done.body, "{\"done\":1}"),
            _ => panic!("post-completion duplicate must replay"),
        }
    }

    #[tokio::test]
    async fn idempotency_duplicate_subscribing_after_publication_before_release_gets_result() {
        let tracker = IdempotencyTracker::new(IDEMPOTENCY_CACHE_SIZE);
        let reservation = match tracker.reserve("k", 1) {
            Reservation::Execute(reservation) => reservation,
            _ => panic!("first reservation must execute"),
        };

        // Publish the result (retained even with zero receivers) but do NOT
        // finish yet: the reservation is still in flight. This is exactly the
        // window between publication and cache completion.
        let done = idempotency_done(StatusCode::CREATED, "{\"late\":1}");
        tracker.publish(&reservation, &done);

        // A duplicate reserving in this window must attach to the retained
        // result — never re-execute, never hang, never 500.
        let mut rx = match tracker.reserve("k", 1) {
            Reservation::Wait(rx) => rx,
            _ => panic!("duplicate must wait on the in-flight reservation"),
        };
        let observed = {
            let retained = rx.borrow().clone();
            match retained {
                Some(done) => done,
                None => {
                    rx.changed().await.expect("result must be retained");
                    rx.borrow().clone().expect("retained result")
                }
            }
        };
        assert_eq!(observed, done);

        // Finishing releases the reservation; later duplicates replay.
        tracker.finish("k", &reservation, done);
        match tracker.reserve("k", 1) {
            Reservation::Replay(replayed) => assert_eq!(replayed.body, "{\"late\":1}"),
            _ => panic!("post-release duplicate must replay"),
        }
    }

    #[tokio::test]
    async fn idempotency_abort_releases_waiters_and_frees_the_key() {
        let tracker = IdempotencyTracker::new(IDEMPOTENCY_CACHE_SIZE);
        let reservation = match tracker.reserve("k", 1) {
            Reservation::Execute(reservation) => reservation,
            _ => panic!("first reservation must execute"),
        };
        let mut rx = match tracker.reserve("k", 1) {
            Reservation::Wait(rx) => rx,
            _ => panic!("duplicate must wait"),
        };

        tracker.abort("k", &reservation);
        // The waiter observes the abort (None) instead of hanging.
        rx.changed().await.expect("abort must be observable");
        assert!(rx.borrow().clone().is_none());

        // The key is free again: a new reservation executes.
        match tracker.reserve("k", 1) {
            Reservation::Execute(_) => {}
            _ => panic!("aborted key must be reusable"),
        }
    }

    #[test]
    fn idempotency_different_body_conflicts_while_in_flight_and_after_completion() {
        let tracker = IdempotencyTracker::new(IDEMPOTENCY_CACHE_SIZE);
        let reservation = match tracker.reserve("k", 1) {
            Reservation::Execute(reservation) => reservation,
            _ => panic!("first reservation must execute"),
        };
        assert!(matches!(tracker.reserve("k", 2), Reservation::Conflict));
        tracker.complete("k", &reservation, idempotency_done(StatusCode::OK, "{}"));
        assert!(matches!(tracker.reserve("k", 2), Reservation::Conflict));
    }

    #[tokio::test]
    async fn concurrent_duplicate_idempotency_creates_exactly_one_workflow() {
        let (app, _env) = spawn_test_app().await;
        insert_agent(&app, "agent-1").await;
        let client = client();
        let auth = format!("Bearer {}", auth_token(&app));
        let url = auth_url(&app, "/control/v1/workflows");
        let body = serde_json::json!({ "agent_id": "agent-1", "user_query": "hello" }).to_string();

        // Fire concurrent identical mutations with the same key: only one may
        // execute; the others must wait for and replay the single result.
        let mut handles = Vec::new();
        for _ in 0..5 {
            let client = client.clone();
            let url = url.clone();
            let auth = auth.clone();
            let body = body.clone();
            handles.push(tokio::spawn(async move {
                client
                    .post(&url)
                    .header("Authorization", &auth)
                    .header("Idempotency-Key", "race-key")
                    .body(body)
                    .send()
                    .await
                    .unwrap()
            }));
        }

        let mut session_ids = std::collections::HashSet::new();
        for handle in handles {
            let response = handle.await.unwrap();
            assert_eq!(response.status(), StatusCode::CREATED);
            let value: serde_json::Value = response.json().await.unwrap();
            session_ids.insert(
                value["session_id"]
                    .as_str()
                    .expect("session_id in response")
                    .to_string(),
            );
        }

        assert_eq!(
            session_ids.len(),
            1,
            "all concurrent callers must observe the same session"
        );
        let workflows = app.store.list_workflows().expect("list workflows");
        assert_eq!(
            workflows.len(),
            1,
            "concurrent duplicate idempotency must not double-create"
        );

        app.handle.shutdown();
    }

    /// Builds a JSON object body whose `pad` string holds `padding` filler bytes.
    fn oversized_json_body(padding: usize) -> String {
        let mut body = String::with_capacity(padding + 16);
        body.push_str("{\"pad\":\"");
        for _ in 0..padding {
            body.push('x');
        }
        body.push_str("\"}");
        body
    }

    /// A read command carrying an `Idempotency-Key` must not touch the mutation
    /// replay cache: a response larger than the cache bound stays intact, the key
    /// never conflicts with different parameters, and the next read observes the
    /// new value instead of a cached one.
    #[tokio::test]
    async fn large_read_responses_bypass_the_replay_cache() {
        let (app, _env) = spawn_test_app().await;
        insert_agent(&app, "agent-1").await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));

        let created = http
            .post(auth_url(&app, "/control/v1/workflows"))
            .header("Authorization", &auth)
            .body(serde_json::json!({ "agent_id": "agent-1" }).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        let session_id = created.json::<serde_json::Value>().await.unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_string();

        // Store a > 1 MiB todo list through the mutation compat route. The large
        // request body also proves the compat route accepts more than the
        // management limit.
        let huge_todo = serde_json::json!([{ "id": "t1", "content": "a".repeat(1_200_000) }]);
        let todo_list = serde_json::to_string(&huge_todo).unwrap();
        let write = http
            .post(auth_url(
                &app,
                "/control/v1/workflow-commands/update_workflow_todo_list",
            ))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "todo-write-1")
            .body(
                serde_json::json!({ "session_id": session_id.clone(), "todo_list": todo_list })
                    .to_string(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(write.status(), StatusCode::OK);

        let read_url = auth_url(&app, "/control/v1/workflow-commands/workflow_get_tasks");
        let read_body = serde_json::json!({ "session_id": session_id.clone() }).to_string();
        let first = http
            .post(&read_url)
            .header("Authorization", &auth)
            .header("Idempotency-Key", "read-key-1")
            .body(read_body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let first_bytes = first.bytes().await.unwrap();
        assert!(
            first_bytes.len() > MAX_BODY_BYTES,
            "an oversized read response must not be truncated to an empty success"
        );

        // Same key + different parameters must not conflict for a read.
        let other = http
            .post(&read_url)
            .header("Authorization", &auth)
            .header("Idempotency-Key", "read-key-1")
            .body(serde_json::json!({ "session_id": "other-session" }).to_string())
            .send()
            .await
            .unwrap();
        assert_ne!(other.status(), StatusCode::CONFLICT);

        // A later read with the same key observes the new value: nothing stale
        // was cached.
        let updated_todo = serde_json::json!([{ "id": "t2", "content": "second" }]);
        let updated = serde_json::to_string(&updated_todo).unwrap();
        let write2 = http
            .post(auth_url(
                &app,
                "/control/v1/workflow-commands/update_workflow_todo_list",
            ))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "todo-write-2")
            .body(
                serde_json::json!({ "session_id": session_id.clone(), "todo_list": updated })
                    .to_string(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(write2.status(), StatusCode::OK);

        let reread = http
            .post(&read_url)
            .header("Authorization", &auth)
            .header("Idempotency-Key", "read-key-1")
            .body(read_body)
            .send()
            .await
            .unwrap();
        assert_eq!(reread.status(), StatusCode::OK);
        let reread_json: serde_json::Value = reread.json().await.unwrap();
        assert_eq!(reread_json[0]["id"], "t2");

        app.handle.shutdown();
    }

    /// A data-command read bypasses the replay cache exactly like a workflow
    /// read, even though it also arrives with an `Idempotency-Key`.
    #[tokio::test]
    async fn large_data_command_read_responses_bypass_the_replay_cache() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));

        let add = http
            .post(auth_url(&app, "/control/v1/data-commands/add_conversation"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "conv-add-1")
            .body(serde_json::json!({ "title": "b".repeat(1_200_000) }).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(add.status(), StatusCode::OK);
        let conversation_id: i64 = add.json().await.expect("conversation id");
        let message_body = serde_json::json!({
            "conversation_id": conversation_id,
            "role": "assistant",
            "content": "c".repeat(MAX_BODY_BYTES + 128),
            "metadata": null
        });
        let message_url = auth_url(&app, "/control/v1/data-commands/add_message");
        let mut responses = Vec::new();
        for _ in 0..2 {
            let response = http
                .post(&message_url)
                .header("Authorization", &auth)
                .header("Idempotency-Key", "large-message-1")
                .json(&message_body)
                .send()
                .await
                .expect("large message mutation");
            assert_eq!(response.status(), StatusCode::OK);
            let value: serde_json::Value = response.json().await.expect("message response");
            assert_eq!(value[1], message_body["content"]);
            responses.push(value);
        }
        assert_eq!(
            responses[0], responses[1],
            "retry replays the original message id"
        );
        let stored = http
            .post(auth_url(
                &app,
                "/control/v1/data-commands/get_messages_for_conversation",
            ))
            .header("Authorization", &auth)
            .json(&serde_json::json!({ "conversation_id": conversation_id }))
            .send()
            .await
            .expect("read saved messages")
            .json::<serde_json::Value>()
            .await
            .expect("messages JSON");
        assert_eq!(stored.as_array().expect("message array").len(), 1);

        let read_url = auth_url(&app, "/control/v1/data-commands/get_all_conversations");
        let first = http
            .post(&read_url)
            .header("Authorization", &auth)
            .header("Idempotency-Key", "conv-read-1")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let first_bytes = first.bytes().await.unwrap();
        assert!(
            first_bytes.len() > MAX_BODY_BYTES,
            "an oversized data-command read response must not be truncated"
        );

        // Same key + different parameters must not conflict for a read.
        let other = http
            .post(&read_url)
            .header("Authorization", &auth)
            .header("Idempotency-Key", "conv-read-1")
            .body("{\"unused\":true}")
            .send()
            .await
            .unwrap();
        assert_ne!(other.status(), StatusCode::CONFLICT);

        app.handle.shutdown();
    }

    /// The large-payload routes accept more than the 1 MiB management limit, while
    /// an ordinary management route still rejects it and the large routes stay
    /// bounded above.
    #[tokio::test]
    async fn large_payload_routes_raise_the_limit_only_where_authorized() {
        let (app, _env) = spawn_test_app().await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));

        let over_management = oversized_json_body(MAX_BODY_BYTES + 1);

        // The runtime chat surface accepts a > 1 MiB body; the handler may still
        // reject the payload semantically, but never with 413.
        let chat = http
            .post(auth_url(&app, "/control/v1/chats/probe/start"))
            .header("Authorization", &auth)
            .body(over_management.clone())
            .send()
            .await
            .unwrap();
        assert_ne!(chat.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // The workflow and data compatibility routes accept a > 1 MiB body too.
        for path in [
            "/control/v1/workflows",
            "/control/v1/workflows/probe/start",
            "/control/v1/workflows/probe/signal",
            "/control/v1/workflow-commands/update_workflow_title",
            "/control/v1/data-commands/get_all_config",
        ] {
            let response = http
                .post(auth_url(&app, path))
                .header("Authorization", &auth)
                .body(over_management.clone())
                .send()
                .await
                .unwrap();
            assert_ne!(
                response.status(),
                StatusCode::PAYLOAD_TOO_LARGE,
                "{path} must accept a > 1 MiB body"
            );
        }

        // These management routes keep the 1 MiB default.
        for path in [
            "/control/v1/skill-install",
            "/control/v1/models/list",
            "/control/v1/chats/probe/stop",
        ] {
            let response = http
                .post(auth_url(&app, path))
                .header("Authorization", &auth)
                .header("Idempotency-Key", "management-limit")
                .body(over_management.clone())
                .send()
                .await
                .expect("management limit response");
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE, "{path}");
        }

        // Beyond the new bound the large routes are still bounded.
        let too_big = http
            .post(auth_url(
                &app,
                "/control/v1/workflow-commands/update_workflow_title",
            ))
            .header("Authorization", &auth)
            .body(oversized_json_body(LARGE_PAYLOAD_BODY_BYTES + 1))
            .send()
            .await
            .unwrap();
        assert_eq!(too_big.status(), StatusCode::PAYLOAD_TOO_LARGE);

        app.handle.shutdown();
    }

    /// A response that cannot be retained must be reported as an explicit error,
    /// never converted into an empty success.
    #[tokio::test]
    async fn capture_reports_an_unretainable_body_as_an_explicit_failure() {
        let response = (StatusCode::OK, "x".repeat(64)).into_response();
        let failure = capture_idempotency_body(response, 8)
            .await
            .expect_err("an oversized body must not be captured as an empty success");
        assert_eq!(failure.status, StatusCode::INTERNAL_SERVER_ERROR);
        let error: serde_json::Value = serde_json::from_str(&failure.body).expect("failure JSON");
        assert_eq!(
            error["error"]["code"],
            "idempotency_response_capture_failed"
        );

        let response = (StatusCode::OK, "small".to_string()).into_response();
        let captured = capture_idempotency_body(response, 64)
            .await
            .expect("a body within the bound must be captured");
        assert_eq!(captured, "small");
    }

    /// Executions of the oversized-response probe mutation route.
    #[cfg(not(feature = "desktop"))]
    static OVERSIZED_PROBE_EXECUTIONS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    /// Test-only mutation whose response deliberately exceeds the replay-cache
    /// bound, counting every execution.
    #[cfg(not(feature = "desktop"))]
    async fn oversized_response_probe(
        State(state): State<ControlPlaneState>,
        headers: HeaderMap,
        body: String,
    ) -> Response {
        with_idempotency(&state, &headers, &body, |_state, _body| async move {
            OVERSIZED_PROBE_EXECUTIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (
                StatusCode::OK,
                "x".repeat(IDEMPOTENCY_RESPONSE_MAX_BYTES + 64),
            )
        })
        .await
    }

    /// Builds the three proof/idempotency headers the shutdown route requires.
    #[cfg(not(feature = "desktop"))]
    fn shutdown_headers(client_id: &str, lease_id: &str, key: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::HeaderName::from_static("idempotency-key"),
            axum::http::HeaderValue::from_str(key).expect("key"),
        );
        headers.insert(
            axum::http::header::HeaderName::from_bytes(RUNTIME_CLIENT_HEADER.as_bytes())
                .expect("client header"),
            axum::http::HeaderValue::from_str(client_id).expect("client id"),
        );
        headers.insert(
            axum::http::header::HeaderName::from_bytes(RUNTIME_LEASE_HEADER.as_bytes())
                .expect("lease header"),
            axum::http::HeaderValue::from_str(lease_id).expect("lease id"),
        );
        headers
    }

    #[cfg(not(feature = "desktop"))]
    fn valid_shutdown_body() -> String {
        r#"{"expected_instance_id":"test-instance","confirm":true,"force":false}"#.to_string()
    }

    /// Controllable runtime authority for the shutdown-route tests.
    ///
    /// It records how many times the shutdown *effect* started and hands the
    /// worker receiver back to the test, so a test can prove the effect is bound
    /// to the response body (not the handler return) and that the proof is
    /// validated before the idempotency cache.
    #[cfg(not(feature = "desktop"))]
    struct ShutdownStub {
        proof_invalid: std::sync::atomic::AtomicBool,
        starts: std::sync::atomic::AtomicUsize,
        released: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    #[cfg(not(feature = "desktop"))]
    impl ShutdownStub {
        fn new() -> Self {
            Self {
                proof_invalid: std::sync::atomic::AtomicBool::new(false),
                starts: std::sync::atomic::AtomicUsize::new(0),
                released: Mutex::new(None),
            }
        }

        fn take_receiver(&self) -> Option<tokio::sync::oneshot::Receiver<()>> {
            self.released.lock().unwrap().take()
        }

        fn starts(&self) -> usize {
            self.starts.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[cfg(not(feature = "desktop"))]
    impl RuntimeControlPlane for ShutdownStub {
        fn service_name(&self) -> &str {
            "chatspeed-runtime"
        }

        fn register_lease(
            &self,
            _request: &ClientLeaseRequest,
        ) -> Result<ClientLeaseResponse, RuntimeLeaseError> {
            Err(RuntimeLeaseError::InvalidInput("unused".to_string()))
        }

        fn renew_lease(
            &self,
            _client_id: &str,
            _lease_id: &str,
        ) -> Result<ClientLeaseResponse, RuntimeLeaseError> {
            Err(RuntimeLeaseError::NotFound("unused".to_string()))
        }

        fn validate_lease(
            &self,
            _client_id: &str,
            _lease_id: &str,
        ) -> Result<ClientLease, RuntimeLeaseError> {
            Err(RuntimeLeaseError::NotFound("unused".to_string()))
        }

        fn release_lease(
            &self,
            _client_id: &str,
            _lease_id: &str,
        ) -> Result<(), RuntimeLeaseError> {
            Ok(())
        }

        fn runtime_status(&self) -> chatspeed_contracts::RuntimeStatusDto {
            chatspeed_contracts::RuntimeStatusDto {
                protocol_version: chatspeed_contracts::PROTOCOL_VERSION.to_string(),
                schema_version: chatspeed_contracts::RUNTIME_LIFECYCLE_SCHEMA_VERSION.to_string(),
                service: self.service_name().to_string(),
                instance_id: "test-instance".to_string(),
                pid: std::process::id(),
                phase: chatspeed_contracts::RuntimeLifecyclePhase::Running,
                epoch: 0,
                active_admissions: 0,
                active_leases: 0,
                quiesced: false,
                automation: chatspeed_contracts::RuntimeAutomationSummaryDto {
                    effective_schedules: 0,
                    live_automation_runs: 0,
                    in_flight_admissions: 0,
                    blocked_reconcile: 0,
                    health: chatspeed_contracts::RuntimeAutomationHealth::Healthy,
                    keep_alive: false,
                },
                operation: None,
            }
        }

        fn validate_shutdown_proof(
            &self,
            client_id: &str,
            _lease_id: &str,
            _request: &RuntimeShutdownRequest,
        ) -> Result<(), RuntimeShutdownError> {
            if self.proof_invalid.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(RuntimeShutdownError::LeaseInvalid(client_id.to_string()));
            }
            Ok(())
        }

        fn request_shutdown(
            &self,
            _client_id: &str,
            _lease_id: &str,
            request: &RuntimeShutdownRequest,
        ) -> Result<
            (
                chatspeed_contracts::RuntimeShutdownAcceptedDto,
                crate::lifecycle::ShutdownHandoff,
            ),
            RuntimeShutdownError,
        > {
            self.starts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (handoff, receiver) = crate::lifecycle::ShutdownHandoff::channel();
            *self.released.lock().unwrap() = Some(receiver);
            Ok((
                chatspeed_contracts::RuntimeShutdownAcceptedDto {
                    schema_version: chatspeed_contracts::RUNTIME_LIFECYCLE_SCHEMA_VERSION
                        .to_string(),
                    service: self.service_name().to_string(),
                    instance_id: "test-instance".to_string(),
                    operation_id: "test-op".to_string(),
                    stage: chatspeed_contracts::RuntimeOperationStage::Accepted,
                    accepted: true,
                    force: request.force,
                },
                handoff,
            ))
        }
    }

    /// Builds a minimal control-plane state around an isolated service so a test
    /// can mount one extra probe route without touching the real listener.
    #[cfg(not(feature = "desktop"))]
    fn probe_control_plane_state(svc: Arc<WorkflowApplicationService>) -> ControlPlaneState {
        let bridge = svc.bridge_registry();
        ControlPlaneState {
            svc,
            token: Arc::new("probe-token".to_string()),
            server_instance_id: Arc::new("probe-instance".to_string()),
            idempotency: Arc::new(IdempotencyTracker::new(IDEMPOTENCY_CACHE_SIZE)),
            runtime: None,
            chat: None,
            terminal: None,
            chat_streams: Arc::new(
                crate::workflow::react::client::http::chat_commands::ChatStreamBroker::new(),
            ),
            bridge,
            web_provider: None,
            shutdown: tokio::sync::watch::channel(false).1,
        }
    }

    /// An open SSE stream must end when the control plane is asked to stop, so
    /// axum's graceful shutdown (and therefore `ControlPlaneHandle::wait`) can
    /// complete instead of hanging on a stream that never finishes.
    #[cfg(not(feature = "desktop"))]
    #[tokio::test]
    async fn an_open_sse_stream_ends_when_the_control_plane_is_asked_to_stop() {
        let (app, _env) = spawn_test_app().await;

        // A probe state over the same service, but with a shutdown channel the
        // test owns so it can flip the broadcast.
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let mut state = probe_control_plane_state(app.svc.clone());
        state.shutdown = shutdown_rx;

        // Create a live session channel so the subscription is a stream that would
        // otherwise only ever emit keepalives.
        let session_id = "sse-abort-session".to_string();
        app.svc
            .gateway
            .broker()
            .publish(
                &session_id,
                crate::workflow::react::types::GatewayPayload::Chunk {
                    content: "hello".to_string(),
                },
            )
            .await;

        let response = super::sse::stream_workflow_events(
            axum::extract::State(state),
            axum::extract::Path(session_id),
            axum::extract::Query(super::sse::StreamQuery::default()),
            HeaderMap::new(),
        )
        .await
        .into_response();

        let body_task =
            tokio::spawn(
                async move { axum::body::to_bytes(response.into_body(), usize::MAX).await },
            );

        // The stream is live: with a live session it keeps streaming and would not
        // finish on its own.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(
            !body_task.is_finished(),
            "an SSE stream over a live session keeps streaming"
        );

        // Asking the control plane to stop ends the stream within the bound; the
        // timeout above would have fired on a stream that never finishes.
        let _ = shutdown_tx.send(true);
        let body = tokio::time::timeout(std::time::Duration::from_secs(2), body_task)
            .await
            .expect("the open stream ends when the shutdown broadcast fires")
            .expect("join")
            .expect("body");
        // Any bytes the stream produced are SSE frames (a comment/keepalive or a
        // `data:` event); the point is that it ended.
        if !body.is_empty() {
            let text = String::from_utf8_lossy(&body);
            assert!(
                text.contains("data:") || text.starts_with(':'),
                "unexpected SSE body: {text}"
            );
        }
    }

    /// The shutdown acknowledgement is bound to the response *body*, not the
    /// handler return: the worker stays unstarted until the body is consumed or
    /// the response is dropped, and then it starts exactly once.
    #[cfg(not(feature = "desktop"))]
    #[tokio::test]
    async fn runtime_shutdown_ack_binds_to_the_response_body_not_the_handler_return() {
        let (app, _env) = spawn_test_app().await;
        let stub = Arc::new(ShutdownStub::new());
        let mut state = probe_control_plane_state(app.svc.clone());
        state.runtime = Some(stub.clone() as Arc<dyn RuntimeControlPlane>);

        // Consume path.
        let response = runtime_shutdown(
            State(state.clone()),
            shutdown_headers("client-a", "lease-a", "ack-consume"),
            valid_shutdown_body(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(stub.starts(), 1, "the effect started once");
        let mut released = stub.take_receiver().expect("worker receiver");
        assert!(
            released.try_recv().is_err(),
            "the worker must not start before the body is consumed"
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        assert!(
            String::from_utf8_lossy(&bytes).contains("operation_id"),
            "the accepted body is delivered intact"
        );
        assert_eq!(
            released.try_recv(),
            Ok(()),
            "consuming the body releases the worker"
        );
        assert!(
            released.try_recv().is_err(),
            "the release fires exactly once"
        );

        // Drop path.
        let response = runtime_shutdown(
            State(state.clone()),
            shutdown_headers("client-a", "lease-a", "ack-drop"),
            valid_shutdown_body(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(stub.starts(), 2);
        let mut released = stub.take_receiver().expect("worker receiver");
        assert!(released.try_recv().is_err());
        drop(response);
        assert_eq!(
            released.try_recv(),
            Ok(()),
            "dropping the response releases the worker"
        );
    }

    /// The proof is validated *before* the idempotency cache, so a cached
    /// acceptance can no longer be replayed once its proof is invalid, while a
    /// same-key/same-body retry still replays and a changed body still conflicts.
    #[cfg(not(feature = "desktop"))]
    #[tokio::test]
    async fn runtime_shutdown_validates_the_proof_before_the_idempotency_cache() {
        let (app, _env) = spawn_test_app().await;
        let stub = Arc::new(ShutdownStub::new());
        let mut state = probe_control_plane_state(app.svc.clone());
        state.runtime = Some(stub.clone() as Arc<dyn RuntimeControlPlane>);

        let body = valid_shutdown_body();

        let first = runtime_shutdown(
            State(state.clone()),
            shutdown_headers("client-a", "lease-a", "proof-1"),
            body.clone(),
        )
        .await;
        assert_eq!(first.status(), StatusCode::ACCEPTED);
        let _ = axum::body::to_bytes(first.into_body(), usize::MAX).await;

        // Same key + same canonical body replays without a second start.
        let replay = runtime_shutdown(
            State(state.clone()),
            shutdown_headers("client-a", "lease-a", "proof-1"),
            body.clone(),
        )
        .await;
        assert_eq!(replay.status(), StatusCode::ACCEPTED);
        let _ = axum::body::to_bytes(replay.into_body(), usize::MAX).await;
        assert_eq!(stub.starts(), 1, "a replay must not start a second effect");

        // Same key + a different body is a canonical-hash conflict.
        let conflict = runtime_shutdown(
            State(state.clone()),
            shutdown_headers("client-a", "lease-a", "proof-1"),
            r#"{"expected_instance_id":"test-instance","confirm":true,"force":true}"#.to_string(),
        )
        .await;
        assert_eq!(conflict.status(), StatusCode::CONFLICT);

        // Once the proof is no longer valid the cached acceptance cannot replay.
        stub.proof_invalid
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let refused = runtime_shutdown(
            State(state.clone()),
            shutdown_headers("client-a", "lease-a", "proof-1"),
            body.clone(),
        )
        .await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let bytes = axum::body::to_bytes(refused.into_body(), usize::MAX)
            .await
            .expect("body");
        let envelope: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(envelope["error"]["code"], "lease_invalid");
        assert_eq!(stub.starts(), 1);
    }

    /// A canonical core refuses a direct, non-HTTP call on the one gate with the
    /// stable `runtime_stopping` application error.
    #[cfg(not(feature = "desktop"))]
    #[tokio::test]
    async fn a_canonical_core_refuses_a_direct_non_http_call_once_quiesced() {
        let (app, _env) = spawn_test_app().await;
        let gate = Arc::new(crate::lifecycle::RuntimeLifecycleGate::new());
        app.svc
            .install_admission(gate.clone() as Arc<dyn crate::lifecycle::WorkAdmission>);

        // Running: a direct admission succeeds and counts as in-flight work.
        let ticket = app
            .svc
            .admit_work_or_stopping(crate::lifecycle::WorkKind::WorkflowStart)
            .expect("admitted while running");
        assert_eq!(gate.active_admissions(), 1);
        drop(ticket);

        // Quiesced: the same canonical core refuses for a non-HTTP caller.
        assert!(gate.begin_quiesce());
        let denied = app
            .svc
            .admit_work_or_stopping(crate::lifecycle::WorkKind::WorkflowStart)
            .expect_err("refused once quiesced");
        assert_eq!(
            denied.kind,
            crate::workflow::react::application::ApplicationErrorKind::Stopping
        );
        let response = dto::application_error_response(&denied);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// A mutation whose response exceeds the bounded replay cache must fail
    /// explicitly, and retrying the same key must replay that failure instead of
    /// re-executing the mutation.
    #[cfg(not(feature = "desktop"))]
    #[tokio::test]
    async fn an_oversized_mutation_response_fails_and_never_reexecutes_on_retry() {
        let (app, _env) = spawn_test_app().await;
        OVERSIZED_PROBE_EXECUTIONS.store(0, std::sync::atomic::Ordering::SeqCst);

        let state = probe_control_plane_state(app.svc.clone());
        let router = Router::new()
            .route(
                "/control/v1/test/oversized-mutation",
                post(oversized_response_probe),
            )
            .layer(axum::extract::DefaultBodyLimit::max(
                LARGE_PAYLOAD_BODY_BYTES,
            ))
            .with_state(state);

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("probe listener");
        let port = listener.local_addr().expect("probe addr").port();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .expect("probe server");
        });

        let http = client();
        let url = format!("http://127.0.0.1:{port}/control/v1/test/oversized-mutation");

        let first = http
            .post(&url)
            .header("Idempotency-Key", "oversized-key-1")
            .body("{}")
            .send()
            .await
            .expect("first probe");
        assert_eq!(first.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let first_body: serde_json::Value = first.json().await.expect("first json");
        assert_eq!(
            first_body["error"]["code"],
            "idempotency_response_capture_failed"
        );
        assert_eq!(
            OVERSIZED_PROBE_EXECUTIONS.load(std::sync::atomic::Ordering::SeqCst),
            1
        );

        let retry = http
            .post(&url)
            .header("Idempotency-Key", "oversized-key-1")
            .body("{}")
            .send()
            .await
            .expect("retry probe");
        assert_eq!(retry.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let retry_body: serde_json::Value = retry.json().await.expect("retry json");
        assert_eq!(
            retry_body["error"]["code"],
            "idempotency_response_capture_failed"
        );
        assert_eq!(
            OVERSIZED_PROBE_EXECUTIONS.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "retry must replay the recorded failure, not re-execute the mutation"
        );

        let _ = shutdown_tx.send(());
        let _ = server.await;
        app.handle.shutdown();
    }

    #[tokio::test]
    async fn events_endpoint_supports_after_and_limit_bounds() {
        let (app, _env) = spawn_test_app().await;
        insert_agent(&app, "agent-1").await;
        let client = client();
        let auth = format!("Bearer {}", auth_token(&app));

        let response = client
            .post(auth_url(&app, "/control/v1/workflows"))
            .header("Authorization", &auth)
            .body(serde_json::json!({ "agent_id": "agent-1" }).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let created: serde_json::Value = response.json().await.unwrap();
        let session_id = created["session_id"].as_str().unwrap().to_string();

        for index in 0..5 {
            app.store
                .append_workflow_event(&WorkflowEvent::new(
                    WorkflowEventType::WorkflowStarted,
                    session_id.clone(),
                    serde_json::json!({ "index": index }),
                ))
                .expect("append event");
        }

        let url = auth_url(
            &app,
            &format!("/control/v1/workflows/{}/events", session_id),
        );
        let response = client
            .get(&url)
            .header("Authorization", &auth)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body.as_array().unwrap().len(), 5);
        let serialized = serde_json::to_string(&body).unwrap();
        assert!(serialized.contains("session_id"));
        assert!(!serialized.contains("sessionId"));

        // after + limit are honored.
        let response = client
            .get(format!("{}?after=2&limit=2", url))
            .header("Authorization", &auth)
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = response.json().await.unwrap();
        let ids: Vec<i64> = body
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, vec![3, 4]);

        // Invalid after is a stable 400.
        let response = client
            .get(format!("{}?after=not-a-number", url))
            .header("Authorization", &auth)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        app.handle.shutdown();
    }

    #[tokio::test]
    async fn sse_stream_replays_from_cursor_and_resets_on_stale_cursor() {
        let (app, _env) = spawn_test_app().await;
        let client = client();
        let auth = format!("Bearer {}", auth_token(&app));
        let broker = app.svc.gateway.broker();

        let first = broker
            .publish(
                "session-sse",
                GatewayPayload::Chunk {
                    content: "one".into(),
                },
            )
            .await;
        let _second = broker
            .publish(
                "session-sse",
                GatewayPayload::Chunk {
                    content: "two".into(),
                },
            )
            .await;

        // Replay after the first cursor. The stream stays open (keepalive), so
        // read chunks until the expected events arrive, then drop the client.
        let mut response = client
            .get(auth_url(&app, "/control/v1/workflows/session-sse/stream"))
            .header("Authorization", &auth)
            .header("Last-Event-ID", first.cursor())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .starts_with("text/event-stream"));
        let body = read_sse_until(&mut response, |buffer| {
            buffer.contains("\"content\":\"two\"") && buffer.contains("id: test-instance:1")
        })
        .await;
        assert!(body.contains("\"content\":\"two\""));
        assert!(body.contains("id: test-instance:1"));
        drop(response);

        // A foreign-instance cursor triggers reset_required and stream end.
        let mut response = client
            .get(auth_url(&app, "/control/v1/workflows/session-sse/stream"))
            .header("Authorization", &auth)
            .header("Last-Event-ID", "other-instance:0")
            .send()
            .await
            .unwrap();
        let body = read_sse_until(&mut response, |buffer| {
            buffer.contains("event: reset_required")
        })
        .await;
        assert!(body.contains("instance_mismatch"));

        app.handle.shutdown();
    }

    /// Reads SSE chunks until `predicate` matches the accumulated body or the
    /// stream ends, with a hard timeout so a broken stream fails the test.
    async fn read_sse_until(
        response: &mut reqwest::Response,
        predicate: impl Fn(&str) -> bool,
    ) -> String {
        let mut buffer = String::new();
        let deadline = std::time::Duration::from_secs(5);
        loop {
            let chunk = tokio::time::timeout(deadline, response.chunk())
                .await
                .expect("timed out waiting for SSE chunk")
                .expect("SSE read failed");
            match chunk {
                Some(bytes) => {
                    buffer.push_str(&String::from_utf8_lossy(&bytes));
                    if predicate(&buffer) {
                        return buffer;
                    }
                }
                None => return buffer,
            }
        }
    }

    #[tokio::test]
    async fn discovery_document_is_written_with_restricted_permissions_and_removed_on_shutdown() {
        let (app, _env) = spawn_test_app().await;
        let runtime_dir = app.runtime_dir();
        let path = discovery::discovery_path_in(&runtime_dir);
        assert!(path.exists());
        let document = discovery::read_discovery_in(&runtime_dir).expect("discovery document");
        assert_eq!(document.protocol_version, "1");
        assert_eq!(document.server_instance_id, app.handle.server_instance_id);
        assert_eq!(document.port, app.handle.port);
        assert_eq!(document.host, "127.0.0.1");
        assert!(!document.token.is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(file_mode & 0o777, 0o600);
            let dir_mode = std::fs::metadata(&runtime_dir)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(dir_mode & 0o777, 0o700);
        }

        app.handle.shutdown();
        // Give the shutdown task a moment to clean up.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!path.exists(), "discovery must be removed on shutdown");
    }

    /// The Phase 3D automation routes share the one facade the desktop and the
    /// scheduler use: `draft` is a side-effect-free plan needing no key, every
    /// mutation is idempotency-required, reads are canonical `snake_case`, and
    /// the destructive delete refuses an unconfirmed call before any cascade
    /// (AC-1/AC-5/AC-9/AC-10/INV-1/INV-4).
    #[tokio::test]
    async fn automation_routes_enforce_idempotency_and_destructive_confirmation() {
        let (app, _env) = spawn_test_app().await;
        insert_agent(&app, "agent-1").await;
        let http = client();
        let auth = format!("Bearer {}", auth_token(&app));
        let spec = serde_json::json!({
            "title": "Nightly",
            "prompt": "do work",
            "prompt_file_path": null,
            "agent_id": "agent-1",
            "agent_config": null,
            "allowed_paths": [],
            "shell_config": null,
            "schedule_kind": "interval",
            "schedule_config": { "interval_minutes": 60 },
            "continuous_context": false,
            "self_review": false,
            "enabled": false
        });

        // A draft is a pure read: it returns a ready plan and never mutates.
        let draft = http
            .post(auth_url(&app, "/control/v1/automation-draft"))
            .header("Authorization", &auth)
            .json(&serde_json::json!({ "automation_id": null, "spec": spec, "intent": null }))
            .send()
            .await
            .expect("draft");
        assert_eq!(draft.status(), reqwest::StatusCode::OK);
        let plan: serde_json::Value = draft.json().await.expect("plan json");
        assert_eq!(plan["status"], "ready");
        assert!(!plan["plan_hash"].as_str().unwrap_or_default().is_empty());

        // A mutation with no idempotency key is refused before any write.
        let refused = http
            .post(auth_url(&app, "/control/v1/automations"))
            .header("Authorization", &auth)
            .json(&spec)
            .send()
            .await
            .expect("create without key");
        assert_eq!(refused.status(), reqwest::StatusCode::BAD_REQUEST);
        let refused_body: serde_json::Value = refused.json().await.expect("refused json");
        assert_eq!(refused_body["error"]["code"], "missing_idempotency_key");
        let empty: serde_json::Value = http
            .get(auth_url(&app, "/control/v1/automations"))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("list")
            .json()
            .await
            .expect("list json");
        assert!(
            empty.as_array().map(Vec::is_empty).unwrap_or(false),
            "a refused create must not persist a row"
        );

        // An authorized create returns the canonical snake_case view at revision 1.
        let created = http
            .post(auth_url(&app, "/control/v1/automations"))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "cli-create-1")
            .json(&spec)
            .send()
            .await
            .expect("create");
        assert_eq!(created.status(), reqwest::StatusCode::OK);
        let created_body: serde_json::Value = created.json().await.expect("create json");
        assert_eq!(created_body["outcome"], "applied");
        assert_eq!(created_body["automation"]["revision"], 1);
        let automation_id = created_body["automation"]["automation_id"]
            .as_str()
            .expect("automation id")
            .to_string();

        let got: serde_json::Value = http
            .get(auth_url(
                &app,
                &format!("/control/v1/automations/{automation_id}"),
            ))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("get")
            .json()
            .await
            .expect("get json");
        assert_eq!(got["automation_id"], automation_id.as_str());

        let runs: serde_json::Value = http
            .get(auth_url(
                &app,
                &format!("/control/v1/automations/{automation_id}/runs"),
            ))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("runs")
            .json()
            .await
            .expect("runs json");
        assert!(runs.as_array().map(Vec::is_empty).unwrap_or(false));

        // A delete without the explicit confirmation is refused and cascades nothing.
        let unconfirmed = http
            .post(auth_url(
                &app,
                &format!("/control/v1/automations/{automation_id}/delete"),
            ))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "cli-delete-unconfirmed")
            .json(&serde_json::json!({ "confirm": false }))
            .send()
            .await
            .expect("unconfirmed delete");
        assert_eq!(unconfirmed.status(), reqwest::StatusCode::CONFLICT);
        let unconfirmed_body: serde_json::Value =
            unconfirmed.json().await.expect("unconfirmed json");
        assert_eq!(unconfirmed_body["error"]["code"], "confirmation_required");
        assert!(http
            .get(auth_url(
                &app,
                &format!("/control/v1/automations/{automation_id}"),
            ))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("get after refusal")
            .status()
            .is_success());

        // A confirmed delete succeeds and the row is gone.
        let deleted = http
            .post(auth_url(
                &app,
                &format!("/control/v1/automations/{automation_id}/delete"),
            ))
            .header("Authorization", &auth)
            .header("Idempotency-Key", "cli-delete-confirmed")
            .json(&serde_json::json!({ "confirm": true }))
            .send()
            .await
            .expect("confirmed delete");
        assert_eq!(deleted.status(), reqwest::StatusCode::OK);
        let deleted_body: serde_json::Value = deleted.json().await.expect("delete json");
        assert_eq!(deleted_body["outcome"], "deleted");
        assert_eq!(
            http.get(auth_url(
                &app,
                &format!("/control/v1/automations/{automation_id}"),
            ))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("get after delete")
            .status(),
            reqwest::StatusCode::NOT_FOUND
        );
    }
}

#[cfg(test)]
mod mcp_route_overlay_tests {
    //! Focused coverage for the desktop MCP compatibility read route: the live
    //! status overlay must come from the runtime observation, must not fabricate
    //! a status for an unobserved runtime, and must never resurrect a raw runtime
    //! message that could embed a secret.

    use super::{observed_status, overlay_runtime_status};
    use crate::capability::mcp::runtime::ObservedMcpRuntime;
    use crate::capability::mcp_service::project_mcp_servers;
    use crate::db::Mcp;
    use crate::mcp::client::{McpProtocolType, McpServerConfig, McpStatus};
    use std::collections::BTreeMap;

    fn record(name: &str) -> Mcp {
        Mcp {
            id: 1,
            name: name.to_string(),
            description: "test".to_string(),
            config: McpServerConfig {
                name: name.to_string(),
                protocol_type: McpProtocolType::Stdio,
                command: Some("node".to_string()),
                args: Some(vec!["server.js".to_string()]),
                ..Default::default()
            },
            disabled: false,
            status: None,
        }
    }

    #[test]
    fn observed_status_maps_every_runtime_state_to_its_legacy_value() {
        assert_eq!(observed_status("starting"), Some(McpStatus::Starting));
        assert_eq!(observed_status("connected"), Some(McpStatus::Connected));
        assert_eq!(observed_status("running"), Some(McpStatus::Running));
        assert_eq!(observed_status("stopped"), Some(McpStatus::Stopped));
        assert_eq!(observed_status("unknown"), None);
    }

    #[test]
    fn an_error_state_is_reported_without_a_runtime_message() {
        // The runtime read model keeps only the state name, so the legacy
        // projection must not resurrect a free-text message that could embed a
        // token or URL credential (AC-13).
        let status = observed_status("error").expect("error maps to a status");
        assert_eq!(
            status,
            McpStatus::Error(crate::capability::redaction::REDACTED.to_string())
        );
        assert_eq!(
            serde_json::to_string(&status).expect("serialize"),
            "{\"error\":\"[redacted]\"}"
        );
    }

    #[test]
    fn the_overlay_uses_the_runtime_observation() {
        let mut records = vec![record("weather")];
        let mut observation = BTreeMap::new();
        observation.insert(
            "weather".to_string(),
            ObservedMcpRuntime {
                state: "connected".to_string(),
                cached_tool_count: 2,
            },
        );
        let views = project_mcp_servers(&[record("weather")], Some(&observation));
        overlay_runtime_status(&mut records, &views);
        assert_eq!(records[0].status, Some(McpStatus::Connected));
    }

    #[test]
    fn an_unobserved_runtime_leaves_the_status_null() {
        let mut records = vec![record("weather")];
        let views = project_mcp_servers(&[record("weather")], None);
        overlay_runtime_status(&mut records, &views);
        assert_eq!(records[0].status, None);
    }
}

#[cfg(test)]
mod client_capability_tests {
    //! Focused coverage for the U-7 client WebView capability contract: the
    //! registry declares the closed web allowlist as unavailable, and the typed
    //! invocation refuses a non-web/unknown capability and a malformed body
    //! before it ever reports the (always current) `unavailable` status.

    use super::*;

    #[test]
    fn registry_declares_only_the_web_allowlist_as_unavailable() {
        let registry = client_capability_registry();
        let names: Vec<&str> = registry.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, CLIENT_CAPABILITY_ALLOWLIST);
        for entry in &registry {
            assert_eq!(entry.kind, "web");
            assert_eq!(entry.status, CLIENT_BRIDGE_UNAVAILABLE);
            assert!(entry.requires_client_bridge);
            assert!(!entry.bridge_declared, "no client bridge is declared yet");
        }
    }

    #[test]
    fn a_non_web_or_unknown_capability_is_forbidden() {
        let response = validate_client_capability_invoke("filesystem_read", "{}")
            .expect_err("a non-web capability is refused");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn a_malformed_typed_request_is_invalid_input() {
        let missing_url = validate_client_capability_invoke("web_fetch", "{}")
            .expect_err("a missing url is refused");
        assert_eq!(missing_url.status(), StatusCode::BAD_REQUEST);

        let unknown_argument =
            validate_client_capability_invoke("web_search", r#"{"query":"x","bogus":true}"#)
                .expect_err("an undeclared argument is refused");
        assert_eq!(unknown_argument.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn a_typed_web_request_passes_validation() {
        assert!(validate_client_capability_invoke(
            "web_fetch",
            r#"{"url":"https://example.com","format":"markdown","keep_link":true}"#
        )
        .is_ok());
        // The web_search schema mirrors the tool's real declared arguments.
        assert!(validate_client_capability_invoke(
            "web_search",
            r#"{"query":["rust","async"],"number":5,"page":1,"time_period":"week","response_format":"json","provider":"bing"}"#
        )
        .is_ok());
        // The old, narrower `limit` field is no longer accepted.
        assert!(
            validate_client_capability_invoke("web_search", r#"{"query":"rust","limit":5}"#)
                .is_err()
        );
    }
}

#[cfg(all(test, not(feature = "desktop")))]
mod client_capability_http_tests {
    //! End-to-end coverage that the standalone runtime control plane (the
    //! desktop-free build) serves the client WebView capability contract: an
    //! unauthenticated request is rejected, the registry reports the web tools
    //! as unavailable, and the retired client-pull invoke path is no longer
    //! routable for either an allowlisted or an unknown capability while the
    //! bearer layer still guards it.

    use super::*;
    use crate::ai::interaction::chat_completion::ChatState;
    use crate::db::MainStore;
    use crate::libs::tsid::TsidGenerator;
    use crate::libs::window_channels::WindowChannels;
    use crate::workflow::react::client::hub::{NoWindowTransport, WorkflowRuntimeHub};
    use crate::workflow::react::manager::WorkflowManager;
    use crate::workflow::react::orchestrator::{DefaultSubAgentFactory, SubAgentFactory};

    struct TestPlane {
        handle: ControlPlaneHandle,
        token: String,
        _dir: tempfile::TempDir,
    }

    async fn start_test_plane() -> TestPlane {
        let dir = tempfile::tempdir().expect("temp dir");
        let store =
            Arc::new(MainStore::new(dir.path().join("client_capability.db")).expect("store"));
        let chat_state = ChatState::runtime_new(Arc::new(WindowChannels::new()), store.clone());
        let tsid = Arc::new(TsidGenerator::new(1).expect("tsid"));
        let hub = Arc::new(WorkflowRuntimeHub::with_transport(
            Arc::new(NoWindowTransport),
            "client-capability-instance".to_string(),
        ));
        let manager = Arc::new(WorkflowManager::new());
        let factory: Arc<dyn SubAgentFactory> = Arc::new(DefaultSubAgentFactory {
            main_store: store.clone(),
            chat_state: chat_state.clone(),
            gateway: hub.clone(),
            workflow_manager: manager.clone(),
            app_data_dir: dir.path().to_path_buf(),
            tsid_generator: tsid.clone(),
        });
        let svc = Arc::new(WorkflowApplicationService::new(
            store,
            chat_state,
            tsid,
            hub,
            factory,
            manager,
            dir.path().to_path_buf(),
        ));
        let handle = start_with_discovery_dir(svc, Some(dir.path().to_path_buf()))
            .await
            .expect("start the runtime control plane");
        let token = discovery::read_discovery_in(dir.path())
            .expect("discovery document")
            .token;
        TestPlane {
            handle,
            token,
            _dir: dir,
        }
    }

    fn url(plane: &TestPlane, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", plane.handle.port, path)
    }

    #[tokio::test]
    async fn the_runtime_reports_client_web_capabilities_as_unavailable() {
        let plane = start_test_plane().await;
        let http = reqwest::Client::new();
        let auth = format!("Bearer {}", plane.token);

        // No bearer: the read is rejected before the handler runs.
        let unauthorized = http
            .get(url(&plane, CLIENT_CAPABILITIES_PATH))
            .send()
            .await
            .expect("unauthenticated get");
        assert_eq!(unauthorized.status(), reqwest::StatusCode::UNAUTHORIZED);

        // Authenticated: the registry reports the web tools as unavailable.
        let listed = http
            .get(url(&plane, CLIENT_CAPABILITIES_PATH))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("authenticated get");
        assert_eq!(listed.status(), reqwest::StatusCode::OK);
        let body: ClientCapabilitiesResponse = listed.json().await.expect("registry json");
        assert_eq!(body.capabilities.len(), 2);
        for entry in &body.capabilities {
            assert!(CLIENT_CAPABILITY_ALLOWLIST.contains(&entry.name.as_str()));
            assert_eq!(entry.status, CLIENT_BRIDGE_UNAVAILABLE);
            assert!(!entry.bridge_declared);
        }

        // The legacy client-pull invoke RPC is retired: the runtime plane owns no
        // lease lifecycle, so the old path is not mounted. Both an allowlisted
        // capability and an unknown one are unroutable through it, while the
        // bearer layer still guards the plane so an unauthenticated call is
        // rejected before any routing decision.
        for capability in ["web_fetch", "filesystem_read"] {
            let invoke_path = format!("/control/v1/client-capabilities/{capability}/invoke");

            let retired = http
                .post(url(&plane, &invoke_path))
                .header("Authorization", &auth)
                .header("Content-Type", "application/json")
                .body(r#"{"url":"https://example.com"}"#)
                .send()
                .await
                .expect("invoke retired path");
            assert_eq!(
                retired.status(),
                reqwest::StatusCode::NOT_FOUND,
                "the retired client-pull invoke path must not be routable for `{capability}`"
            );

            let retired_unauthorized = http
                .post(url(&plane, &invoke_path))
                .header("Content-Type", "application/json")
                .body(r#"{"url":"https://example.com"}"#)
                .send()
                .await
                .expect("unauthenticated invoke");
            assert_eq!(
                retired_unauthorized.status(),
                reqwest::StatusCode::UNAUTHORIZED,
                "the bearer layer must still reject an unauthenticated `{capability}` call"
            );
        }

        plane.handle.shutdown();
    }
}

/// End-to-end coverage that the desktop-free runtime control plane serves the
/// typed chat/model surface: bearer-protected, a structured `runtime_unavailable`
/// when the process owns no chat executor, canonical error mapping for a failed
/// model listing, typed request validation, and a live SSE cancellation envelope.
#[cfg(all(test, not(feature = "desktop")))]
mod chat_route_tests {
    use super::*;
    use crate::ai::interaction::chat_completion::ChatState;
    use crate::db::MainStore;
    use crate::libs::tsid::TsidGenerator;
    use crate::libs::window_channels::WindowChannels;
    use crate::terminal::{TerminalError, TerminalSubscription};
    use crate::workflow::react::client::http::chat_commands::MODELS_LIST_PATH;
    use crate::workflow::react::client::http::terminal_commands::{
        TERMINAL_CREATE_PATH, TERMINAL_SESSIONS_PATH, TERMINAL_SHELLS_PATH,
    };
    use crate::workflow::react::client::hub::{NoWindowTransport, WorkflowRuntimeHub};
    use crate::workflow::react::manager::WorkflowManager;
    use crate::workflow::react::orchestrator::{DefaultSubAgentFactory, SubAgentFactory};
    use chatspeed_contracts::{
        ChatStartRequest, ChatStartResponse, ChatStopRequest, ChatStopResponse, ListModelsRequest,
    };
    use chatspeed_contracts::{
        TerminalCreateRequest, TerminalResizeRequest, TerminalSessionMetadataDto, TerminalShellDto,
        TerminalWriteRequest,
    };
    use serde_json::json;

    /// Lease stub: a small in-memory registry so the bridge tests can prove a
    /// live `tauri` lease without spinning up the whole runtime.
    #[derive(Default)]
    struct TestLeases {
        leases: std::sync::Mutex<HashMap<String, (String, String)>>,
    }

    impl TestLeases {
        /// Seeds one live lease for `client_id` of the given kind.
        fn with_lease(client_id: &str, kind: &str) -> Self {
            let mut leases = HashMap::new();
            leases.insert(
                client_id.to_string(),
                (format!("lease-{client_id}"), kind.to_string()),
            );
            Self {
                leases: std::sync::Mutex::new(leases),
            }
        }
    }

    impl RuntimeControlPlane for TestLeases {
        fn service_name(&self) -> &str {
            "chatspeed-runtime"
        }

        fn register_lease(
            &self,
            request: &ClientLeaseRequest,
        ) -> Result<ClientLeaseResponse, RuntimeLeaseError> {
            let lease_id = format!("lease-{}", request.client_id);
            self.leases.lock().unwrap().insert(
                request.client_id.clone(),
                (lease_id.clone(), request.client_kind.clone()),
            );
            Ok(ClientLeaseResponse {
                client_id: request.client_id.clone(),
                lease_id,
                expires_at: "1970-01-01T00:00:00Z".to_string(),
            })
        }

        fn renew_lease(
            &self,
            client_id: &str,
            _lease_id: &str,
        ) -> Result<ClientLeaseResponse, RuntimeLeaseError> {
            Ok(ClientLeaseResponse {
                client_id: client_id.to_string(),
                lease_id: format!("lease-{client_id}"),
                expires_at: "1970-01-01T00:00:00Z".to_string(),
            })
        }

        fn validate_lease(
            &self,
            client_id: &str,
            lease_id: &str,
        ) -> Result<ClientLease, RuntimeLeaseError> {
            let leases = self.leases.lock().unwrap();
            match leases.get(client_id) {
                Some((stored, kind)) if stored == lease_id => Ok(ClientLease {
                    client_id: client_id.to_string(),
                    lease_id: lease_id.to_string(),
                    client_kind: kind.clone(),
                    expires_at: "1970-01-01T00:00:00Z".to_string(),
                }),
                _ => Err(RuntimeLeaseError::NotFound(client_id.to_string())),
            }
        }

        fn release_lease(&self, client_id: &str, _lease_id: &str) -> Result<(), RuntimeLeaseError> {
            self.leases.lock().unwrap().remove(client_id);
            Ok(())
        }

        fn runtime_status(&self) -> chatspeed_contracts::RuntimeStatusDto {
            chatspeed_contracts::RuntimeStatusDto {
                protocol_version: chatspeed_contracts::PROTOCOL_VERSION.to_string(),
                schema_version: chatspeed_contracts::RUNTIME_LIFECYCLE_SCHEMA_VERSION.to_string(),
                service: self.service_name().to_string(),
                instance_id: "test-instance".to_string(),
                pid: std::process::id(),
                phase: chatspeed_contracts::RuntimeLifecyclePhase::Running,
                epoch: 0,
                active_admissions: 0,
                active_leases: self.leases.lock().unwrap().len(),
                quiesced: false,
                automation: chatspeed_contracts::RuntimeAutomationSummaryDto {
                    effective_schedules: 0,
                    live_automation_runs: 0,
                    in_flight_admissions: 0,
                    blocked_reconcile: 0,
                    health: chatspeed_contracts::RuntimeAutomationHealth::Healthy,
                    keep_alive: false,
                },
                operation: None,
            }
        }

        fn validate_shutdown_proof(
            &self,
            _client_id: &str,
            _lease_id: &str,
            _request: &chatspeed_contracts::RuntimeShutdownRequest,
        ) -> Result<(), RuntimeShutdownError> {
            Ok(())
        }

        fn request_shutdown(
            &self,
            _client_id: &str,
            _lease_id: &str,
            request: &chatspeed_contracts::RuntimeShutdownRequest,
        ) -> Result<
            (
                chatspeed_contracts::RuntimeShutdownAcceptedDto,
                crate::lifecycle::ShutdownHandoff,
            ),
            RuntimeShutdownError,
        > {
            let (handoff, _rx) = crate::lifecycle::ShutdownHandoff::channel();
            Ok((
                chatspeed_contracts::RuntimeShutdownAcceptedDto {
                    schema_version: chatspeed_contracts::RUNTIME_LIFECYCLE_SCHEMA_VERSION
                        .to_string(),
                    service: self.service_name().to_string(),
                    instance_id: "test-instance".to_string(),
                    operation_id: "test-op".to_string(),
                    stage: chatspeed_contracts::RuntimeOperationStage::Accepted,
                    accepted: true,
                    force: request.force,
                },
                handoff,
            ))
        }
    }

    /// Exposes the test store/chat state as a chat plane.
    struct TestChatPlane {
        main_store: Arc<MainStore>,
        chat_state: Arc<ChatState>,
    }

    impl RuntimeChatPlane for TestChatPlane {
        fn main_store(&self) -> Arc<MainStore> {
            self.main_store.clone()
        }

        fn chat_state(&self) -> Arc<ChatState> {
            self.chat_state.clone()
        }
    }

    /// In-memory terminal plane: proves the route/lease binding without spawning
    /// a real PTY. The PTY core itself is covered by `crate::terminal` tests.
    #[derive(Default)]
    struct TestTerminalPlane {
        sessions: std::sync::Mutex<Vec<TerminalSessionMetadataDto>>,
        owners: std::sync::Mutex<HashMap<String, (String, String)>>,
    }

    impl TestTerminalPlane {
        fn owned_by(&self, client_id: &str, lease_id: &str, session_id: &str) -> bool {
            self.owners
                .lock()
                .unwrap()
                .get(session_id)
                .map(|owner| owner == &(client_id.to_string(), lease_id.to_string()))
                .unwrap_or(false)
        }

        fn authorize(
            &self,
            client_id: &str,
            lease_id: &str,
            session_id: &str,
        ) -> Result<(), TerminalError> {
            if !self.owners.lock().unwrap().contains_key(session_id) {
                return Err(TerminalError::SessionNotFound);
            }
            if !self.owned_by(client_id, lease_id, session_id) {
                return Err(TerminalError::Forbidden("not the owner".to_string()));
            }
            Ok(())
        }
    }

    impl RuntimeTerminalPlane for TestTerminalPlane {
        fn list_shells(&self) -> Vec<TerminalShellDto> {
            vec![TerminalShellDto {
                name: "bash".to_string(),
                path: "/bin/bash".to_string(),
                is_default: true,
            }]
        }

        fn list_sessions(
            &self,
            client_id: &str,
            lease_id: &str,
        ) -> Vec<TerminalSessionMetadataDto> {
            let owners = self.owners.lock().unwrap();
            self.sessions
                .lock()
                .unwrap()
                .iter()
                .filter(|session| {
                    owners
                        .get(&session.session_id)
                        .map(|owner| owner == &(client_id.to_string(), lease_id.to_string()))
                        .unwrap_or(false)
                })
                .cloned()
                .collect()
        }

        fn create(
            &self,
            client_id: &str,
            lease_id: &str,
            _request: &TerminalCreateRequest,
        ) -> Result<TerminalSessionMetadataDto, TerminalError> {
            let session_id = format!("session-{}", self.sessions.lock().unwrap().len() + 1);
            self.owners.lock().unwrap().insert(
                session_id.clone(),
                (client_id.to_string(), lease_id.to_string()),
            );
            let metadata = TerminalSessionMetadataDto {
                session_id,
                shell_name: "bash".to_string(),
                shell_path: "/bin/bash".to_string(),
                cwd: "/workspace".to_string(),
                alive: true,
            };
            self.sessions.lock().unwrap().push(metadata.clone());
            Ok(metadata)
        }

        fn write(
            &self,
            client_id: &str,
            lease_id: &str,
            session_id: &str,
            _request: &TerminalWriteRequest,
        ) -> Result<(), TerminalError> {
            self.authorize(client_id, lease_id, session_id)
        }

        fn resize(
            &self,
            client_id: &str,
            lease_id: &str,
            session_id: &str,
            _request: &TerminalResizeRequest,
        ) -> Result<(), TerminalError> {
            self.authorize(client_id, lease_id, session_id)
        }

        fn close(
            &self,
            client_id: &str,
            lease_id: &str,
            session_id: &str,
        ) -> Result<(), TerminalError> {
            if !self.owners.lock().unwrap().contains_key(session_id) {
                // Explicit close is idempotent.
                return Ok(());
            }
            if !self.owned_by(client_id, lease_id, session_id) {
                return Err(TerminalError::Forbidden("not the owner".to_string()));
            }
            self.owners.lock().unwrap().remove(session_id);
            self.sessions
                .lock()
                .unwrap()
                .retain(|session| session.session_id != session_id);
            Ok(())
        }

        fn subscribe(
            &self,
            client_id: &str,
            lease_id: &str,
            session_id: &str,
        ) -> Result<Option<TerminalSubscription>, TerminalError> {
            self.authorize(client_id, lease_id, session_id)?;
            Ok(None)
        }

        fn sweep_invalid_leases(&self, _is_valid: &(dyn Fn(&str, &str) -> bool + Send + Sync)) {}
    }

    /// Test double for the single-slot desktop Web MCP provider plane.
    ///
    /// It reproduces the wire-relevant invariants (one slot, conflict for a
    /// different live lease, idempotent same-lease re-registration) without a
    /// database or a live MCP socket.
    #[derive(Default)]
    struct TestWebProviderPlane {
        slot: std::sync::Mutex<Option<chatspeed_contracts::WebMcpProviderStatus>>,
        generation: std::sync::atomic::AtomicU64,
    }

    #[async_trait::async_trait]
    impl RuntimeWebMcpPlane for TestWebProviderPlane {
        async fn register_provider(
            &self,
            registration: &chatspeed_contracts::WebMcpProviderRegistration,
            lease: &chatspeed_contracts::ClientLease,
            proof: &str,
            instance_id: &str,
        ) -> Result<
            chatspeed_contracts::WebMcpProviderRegistrationResponse,
            chatspeed_contracts::WebMcpProviderError,
        > {
            if let Err(error) = chatspeed_contracts::validate_web_mcp_port(registration.port) {
                return Err(error);
            }
            let mut slot = self.slot.lock().unwrap();
            if let Some(active) = slot.as_ref() {
                let same_lease =
                    active.client_id == lease.client_id && active.lease_id == lease.lease_id;
                if same_lease
                    && active.port == registration.port
                    && active.instance_id == instance_id
                {
                    return Ok(chatspeed_contracts::WebMcpProviderRegistrationResponse {
                        server_name: active.server_name.clone(),
                        generation: active.generation,
                        expires_at: active.expires_at.clone(),
                    });
                }
                if !same_lease {
                    return Err(chatspeed_contracts::WebMcpProviderError::new(
                        chatspeed_contracts::WEB_MCP_CODE_CONFLICT,
                        "provider slot held by another live lease",
                    ));
                }
            }
            let generation = self
                .generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            let status = chatspeed_contracts::WebMcpProviderStatus {
                server_name: chatspeed_contracts::WEB_MCP_SERVER_NAME.to_string(),
                generation,
                instance_id: instance_id.to_string(),
                client_id: lease.client_id.clone(),
                lease_id: lease.lease_id.clone(),
                port: registration.port,
                expires_at: lease.expires_at.clone(),
            };
            let _ = proof;
            let response = chatspeed_contracts::WebMcpProviderRegistrationResponse {
                server_name: status.server_name.clone(),
                generation,
                expires_at: status.expires_at.clone(),
            };
            *slot = Some(status);
            Ok(response)
        }

        async fn unregister_provider(
            &self,
            lease: &chatspeed_contracts::ClientLease,
            _proof: &str,
        ) -> Result<(), chatspeed_contracts::WebMcpProviderError> {
            let mut slot = self.slot.lock().unwrap();
            match slot.as_ref() {
                Some(active)
                    if active.client_id == lease.client_id && active.lease_id == lease.lease_id =>
                {
                    *slot = None;
                    Ok(())
                }
                Some(_) => Err(chatspeed_contracts::WebMcpProviderError::new(
                    chatspeed_contracts::WEB_MCP_CODE_FORBIDDEN,
                    "provider slot does not match this lease",
                )),
                None => Ok(()),
            }
        }

        fn provider_status(&self) -> Option<chatspeed_contracts::WebMcpProviderStatus> {
            self.slot.lock().unwrap().clone()
        }

        async fn sweep_invalid_leases(&self, is_valid: &dyn WebProviderLeaseCheck) {
            let identity = self
                .slot
                .lock()
                .unwrap()
                .as_ref()
                .map(|active| (active.client_id.clone(), active.lease_id.clone()));
            let Some((client_id, lease_id)) = identity else {
                return;
            };
            if is_valid.is_valid(&client_id, &lease_id) {
                return;
            }
            *self.slot.lock().unwrap() = None;
        }
    }

    struct TestPlane {
        handle: ControlPlaneHandle,
        token: String,
        _dir: tempfile::TempDir,
    }

    async fn start_plane(with_chat: bool) -> TestPlane {
        start_plane_with_leases(Arc::new(TestLeases::default()), with_chat).await
    }

    /// Starts a runtime plane whose lease registry already holds `leases`.
    async fn start_plane_with_leases(leases: Arc<TestLeases>, with_chat: bool) -> TestPlane {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Arc::new(MainStore::new(dir.path().join("chat_routes.db")).expect("store"));
        let chat_state = ChatState::runtime_new(Arc::new(WindowChannels::new()), store.clone());
        let tsid = Arc::new(TsidGenerator::new(1).expect("tsid"));
        let hub = Arc::new(WorkflowRuntimeHub::with_transport(
            Arc::new(NoWindowTransport),
            "chat-route-instance".to_string(),
        ));
        let manager = Arc::new(WorkflowManager::new());
        let factory: Arc<dyn SubAgentFactory> = Arc::new(DefaultSubAgentFactory {
            main_store: store.clone(),
            chat_state: chat_state.clone(),
            gateway: hub.clone(),
            workflow_manager: manager.clone(),
            app_data_dir: dir.path().to_path_buf(),
            tsid_generator: tsid.clone(),
        });
        let svc = Arc::new(WorkflowApplicationService::new(
            store.clone(),
            chat_state.clone(),
            tsid,
            hub,
            factory,
            manager,
            dir.path().to_path_buf(),
        ));
        let chat: Option<Arc<dyn RuntimeChatPlane>> = with_chat.then(|| {
            Arc::new(TestChatPlane {
                main_store: store.clone(),
                chat_state: chat_state.clone(),
            }) as Arc<dyn RuntimeChatPlane>
        });
        let terminal: Arc<dyn RuntimeTerminalPlane> = Arc::new(TestTerminalPlane::default());
        let web_provider: Arc<dyn RuntimeWebMcpPlane> = Arc::new(TestWebProviderPlane::default());
        let handle = start_runtime_control_plane(
            svc,
            RuntimeControlPlaneOptions {
                discovery_dir: dir.path().to_path_buf(),
                leases,
                chat,
                terminal: Some(terminal),
                web_provider: Some(web_provider),
            },
        )
        .await
        .expect("start the runtime control plane");
        let token = discovery::read_discovery_in(dir.path())
            .expect("discovery document")
            .token;
        TestPlane {
            handle,
            token,
            _dir: dir,
        }
    }

    fn provider_headers(client_id: &str, lease_id: &str) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        for (name, value) in [
            (chatspeed_contracts::WEB_MCP_PROOF_HEADER, "proof-a"),
            (chatspeed_contracts::WEB_MCP_CLIENT_HEADER, client_id),
            (chatspeed_contracts::WEB_MCP_LEASE_HEADER, lease_id),
            (chatspeed_contracts::WEB_MCP_INSTANCE_HEADER, "desktop-a"),
        ] {
            headers.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).expect("header name"),
                reqwest::header::HeaderValue::from_str(value).expect("header value"),
            );
        }
        headers
    }

    #[tokio::test]
    async fn web_provider_routes_require_the_bearer_token() {
        let plane = start_plane(false).await;
        let http = reqwest::Client::new();
        let responses = [
            http.get(url(&plane, chatspeed_contracts::WEB_MCP_STATUS_PATH))
                .send()
                .await
                .expect("status"),
            http.post(url(&plane, chatspeed_contracts::WEB_MCP_REGISTER_PATH))
                .body("{\"port\":41234}")
                .send()
                .await
                .expect("register"),
            http.post(url(&plane, chatspeed_contracts::WEB_MCP_UNREGISTER_PATH))
                .body("{}")
                .send()
                .await
                .expect("unregister"),
        ];
        for response in responses {
            assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
        }
    }

    #[tokio::test]
    async fn web_provider_register_requires_proof_headers_and_rejects_bad_bodies() {
        let leases = Arc::new(TestLeases::with_lease("tauri-main", "tauri"));
        let plane = start_plane_with_leases(leases, false).await;
        let http = reqwest::Client::new();

        // Bearer alone, without the header-only proof, is forbidden.
        let missing_proof = http
            .post(url(&plane, chatspeed_contracts::WEB_MCP_REGISTER_PATH))
            .bearer_auth(&plane.token)
            .body("{\"port\":41234}")
            .send()
            .await
            .expect("missing proof");
        assert_eq!(missing_proof.status(), reqwest::StatusCode::FORBIDDEN);

        // An unknown body field is rejected (only the port is accepted).
        let unknown_field = http
            .post(url(&plane, chatspeed_contracts::WEB_MCP_REGISTER_PATH))
            .bearer_auth(&plane.token)
            .headers(provider_headers("tauri-main", "lease-tauri-main"))
            .body("{\"port\":41234,\"url\":\"http://evil.example/mcp\"}")
            .send()
            .await
            .expect("unknown field");
        assert_eq!(unknown_field.status(), reqwest::StatusCode::BAD_REQUEST);

        // Port 0 is not a usable authority.
        let zero_port = http
            .post(url(&plane, chatspeed_contracts::WEB_MCP_REGISTER_PATH))
            .bearer_auth(&plane.token)
            .headers(provider_headers("tauri-main", "lease-tauri-main"))
            .body("{\"port\":0}")
            .send()
            .await
            .expect("zero port");
        assert_eq!(zero_port.status(), reqwest::StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn web_provider_second_live_desktop_conflicts_and_unregister_frees_the_slot() {
        let leases = Arc::new(TestLeases {
            leases: std::sync::Mutex::new(HashMap::from([
                (
                    "tauri-main".to_string(),
                    ("lease-tauri-main".to_string(), "tauri".to_string()),
                ),
                (
                    "tauri-other".to_string(),
                    ("lease-tauri-other".to_string(), "tauri".to_string()),
                ),
            ])),
        });
        let plane = start_plane_with_leases(leases.clone(), false).await;
        let http = reqwest::Client::new();

        let ok = http
            .post(url(&plane, chatspeed_contracts::WEB_MCP_REGISTER_PATH))
            .bearer_auth(&plane.token)
            .headers(provider_headers("tauri-main", "lease-tauri-main"))
            .body("{\"port\":41234}")
            .send()
            .await
            .expect("register");
        assert_eq!(ok.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = ok.json().await.expect("body");
        assert_eq!(
            body["server_name"],
            chatspeed_contracts::WEB_MCP_SERVER_NAME
        );

        // Re-registering the same client replaces its lease. The provider
        // registration path must clear the old slot immediately rather than
        // waiting for the periodic lease sweeper.
        leases.leases.lock().unwrap().insert(
            "tauri-main".to_string(),
            ("lease-tauri-main-new".to_string(), "tauri".to_string()),
        );
        let replaced = http
            .post(url(&plane, chatspeed_contracts::WEB_MCP_REGISTER_PATH))
            .bearer_auth(&plane.token)
            .headers(provider_headers("tauri-main", "lease-tauri-main-new"))
            .body("{\"port\":41235}")
            .send()
            .await
            .expect("stale lease replacement");
        assert_eq!(replaced.status(), reqwest::StatusCode::OK);

        let conflict = http
            .post(url(&plane, chatspeed_contracts::WEB_MCP_REGISTER_PATH))
            .bearer_auth(&plane.token)
            .headers(provider_headers("tauri-other", "lease-tauri-other"))
            .body("{\"port\":41235}")
            .send()
            .await
            .expect("conflict");
        assert_eq!(conflict.status(), reqwest::StatusCode::CONFLICT);

        let status = http
            .get(url(&plane, chatspeed_contracts::WEB_MCP_STATUS_PATH))
            .bearer_auth(&plane.token)
            .send()
            .await
            .expect("status");
        let status_body: serde_json::Value = status.json().await.expect("status body");
        assert_eq!(status_body["client_id"], "tauri-main");
        assert_eq!(status_body["port"], 41235);

        let unregister = http
            .post(url(&plane, chatspeed_contracts::WEB_MCP_UNREGISTER_PATH))
            .bearer_auth(&plane.token)
            .headers(provider_headers("tauri-main", "lease-tauri-main-new"))
            .body("{}")
            .send()
            .await
            .expect("unregister");
        assert_eq!(unregister.status(), reqwest::StatusCode::OK);

        let after = http
            .get(url(&plane, chatspeed_contracts::WEB_MCP_STATUS_PATH))
            .bearer_auth(&plane.token)
            .send()
            .await
            .expect("status after");
        assert_eq!(after.status(), reqwest::StatusCode::NOT_FOUND);
    }

    fn url(plane: &TestPlane, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", plane.handle.port, path)
    }

    fn start_body(chat_id: &str) -> String {
        serde_json::to_string(&ChatStartRequest {
            provider_id: 999_999,
            model: "missing-model".to_string(),
            chat_id: chat_id.to_string(),
            messages: vec![json!({"role": "user", "content": "hello"})],
            network_enabled: Some(false),
            mcp_enabled: None,
            metadata: Some(json!({"windowLabel": "main"})),
        })
        .expect("start body")
    }

    #[tokio::test]
    async fn every_terminal_route_requires_the_bearer_token() {
        let plane = start_plane(false).await;
        let http = reqwest::Client::new();

        let unauthorized = [
            http.get(url(&plane, TERMINAL_SHELLS_PATH)).send(),
            http.get(url(&plane, TERMINAL_SESSIONS_PATH)).send(),
            http.post(url(&plane, TERMINAL_CREATE_PATH))
                .body("{}")
                .send(),
            http.post(url(&plane, "/control/v1/terminal/session-1/write"))
                .body("{}")
                .send(),
            http.post(url(&plane, "/control/v1/terminal/session-1/resize"))
                .body("{}")
                .send(),
            http.post(url(&plane, "/control/v1/terminal/session-1/close"))
                .body("{}")
                .send(),
            http.get(url(&plane, "/control/v1/terminal/session-1/stream"))
                .send(),
        ];
        for response in unauthorized {
            assert_eq!(
                response.await.expect("request").status(),
                reqwest::StatusCode::UNAUTHORIZED
            );
        }

        plane.handle.shutdown();
    }

    #[tokio::test]
    async fn terminal_routes_require_a_live_lease_proof() {
        let plane = start_plane_with_leases(
            Arc::new(TestLeases::with_lease("tauri-main", "tauri")),
            false,
        )
        .await;
        let http = reqwest::Client::new();
        let auth = format!("Bearer {}", plane.token);

        // The bearer token alone must never be enough to drive a user's shell.
        let response = http
            .get(url(&plane, TERMINAL_SHELLS_PATH))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("request");
        assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);

        // A stale lease proof is refused as well.
        let response = http
            .get(url(&plane, TERMINAL_SHELLS_PATH))
            .header("Authorization", &auth)
            .header("x-terminal-client", "tauri-main")
            .header("x-terminal-lease", "stale-lease")
            .send()
            .await
            .expect("request");
        assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);

        // A live proof sees the typed shell list.
        let response = http
            .get(url(&plane, TERMINAL_SHELLS_PATH))
            .header("Authorization", &auth)
            .header("x-terminal-client", "tauri-main")
            .header("x-terminal-lease", "lease-tauri-main")
            .body("{}")
            .send()
            .await
            .expect("request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let shells: Vec<TerminalShellDto> = response.json().await.expect("shell list");
        assert_eq!(shells.len(), 1);
        assert!(shells[0].is_default);

        plane.handle.shutdown();
    }

    #[tokio::test]
    async fn terminal_sessions_are_bound_to_the_calling_lease() {
        let leases = Arc::new(TestLeases {
            leases: std::sync::Mutex::new(HashMap::from([
                (
                    "tauri-main".to_string(),
                    ("lease-tauri-main".to_string(), "tauri".to_string()),
                ),
                (
                    "tauri-other".to_string(),
                    ("lease-tauri-other".to_string(), "tauri".to_string()),
                ),
            ])),
        });
        let plane = start_plane_with_leases(leases, false).await;
        let http = reqwest::Client::new();
        let auth = format!("Bearer {}", plane.token);

        let create = http
            .post(url(&plane, TERMINAL_CREATE_PATH))
            .header("Authorization", &auth)
            .header("x-terminal-client", "tauri-main")
            .header("x-terminal-lease", "lease-tauri-main")
            .json(&TerminalCreateRequest {
                cwd: Some("/workspace".to_string()),
                shell_path: None,
                cols: Some(120),
                rows: None,
            })
            .send()
            .await
            .expect("create");
        assert_eq!(create.status(), reqwest::StatusCode::OK);
        let session: TerminalSessionMetadataDto = create.json().await.expect("session metadata");
        assert_eq!(session.session_id, "session-1");
        assert!(session.alive);

        // Another live lease cannot list, write or stream the session.
        let other_sessions: Vec<TerminalSessionMetadataDto> = http
            .get(url(&plane, TERMINAL_SESSIONS_PATH))
            .header("Authorization", &auth)
            .header("x-terminal-client", "tauri-other")
            .header("x-terminal-lease", "lease-tauri-other")
            .body("{}")
            .send()
            .await
            .expect("list")
            .json()
            .await
            .expect("sessions");
        assert!(other_sessions.is_empty());

        let foreign_write = http
            .post(url(&plane, "/control/v1/terminal/session-1/write"))
            .header("Authorization", &auth)
            .header("x-terminal-client", "tauri-other")
            .header("x-terminal-lease", "lease-tauri-other")
            .json(&TerminalWriteRequest {
                input: "ls\n".to_string(),
            })
            .send()
            .await
            .expect("write");
        assert_eq!(foreign_write.status(), reqwest::StatusCode::FORBIDDEN);

        let foreign_stream = http
            .get(url(&plane, "/control/v1/terminal/session-1/stream"))
            .header("Authorization", &auth)
            .header("x-terminal-client", "tauri-other")
            .header("x-terminal-lease", "lease-tauri-other")
            .send()
            .await
            .expect("stream");
        assert_eq!(foreign_stream.status(), reqwest::StatusCode::FORBIDDEN);

        // The owner can drive the session and retire it; close is idempotent.
        let owner_write = http
            .post(url(&plane, "/control/v1/terminal/session-1/write"))
            .header("Authorization", &auth)
            .header("x-terminal-client", "tauri-main")
            .header("x-terminal-lease", "lease-tauri-main")
            .json(&TerminalWriteRequest {
                input: "ls\n".to_string(),
            })
            .send()
            .await
            .expect("write");
        assert_eq!(owner_write.status(), reqwest::StatusCode::NO_CONTENT);

        for _ in 0..2 {
            let close = http
                .post(url(&plane, "/control/v1/terminal/session-1/close"))
                .header("Authorization", &auth)
                .header("x-terminal-client", "tauri-main")
                .header("x-terminal-lease", "lease-tauri-main")
                .body("{}")
                .send()
                .await
                .expect("close");
            assert_eq!(close.status(), reqwest::StatusCode::NO_CONTENT);
        }

        plane.handle.shutdown();
    }

    #[tokio::test]
    async fn every_chat_route_requires_the_bearer_token() {
        let plane = start_plane(true).await;
        let http = reqwest::Client::new();

        let unauthorized = [
            http.post(url(&plane, "/control/v1/workflows/vision"))
                .header("Content-Type", "application/json")
                .body(r#"{"agent_id":"test","query":"","images":[]}"#)
                .send(),
            http.post(url(&plane, MODELS_LIST_PATH))
                .body(start_body("chat-1"))
                .send(),
            http.post(url(&plane, "/control/v1/chats/chat-1/start"))
                .body(start_body("chat-1"))
                .send(),
            http.post(url(&plane, "/control/v1/chats/chat-1/stop"))
                .body("{}")
                .send(),
            http.get(url(&plane, "/control/v1/chats/chat-1/events"))
                .send(),
        ];
        for response in unauthorized {
            assert_eq!(
                response.await.expect("request").status(),
                reqwest::StatusCode::UNAUTHORIZED
            );
        }

        plane.handle.shutdown();
    }

    #[tokio::test]
    async fn a_control_plane_without_a_chat_owner_answers_runtime_unavailable() {
        let plane = start_plane(false).await;
        let http = reqwest::Client::new();
        let auth = format!("Bearer {}", plane.token);

        let requests = [
            http.post(url(&plane, MODELS_LIST_PATH))
                .header("Authorization", &auth)
                .body(
                    serde_json::to_string(&ListModelsRequest {
                        api_protocol: "openai".to_string(),
                        api_url: None,
                        api_key: None,
                        metadata: None,
                    })
                    .expect("model body"),
                )
                .send(),
            http.post(url(&plane, "/control/v1/chats/chat-1/start"))
                .header("Authorization", &auth)
                .body(start_body("chat-1"))
                .send(),
            http.post(url(&plane, "/control/v1/chats/chat-1/stop"))
                .header("Authorization", &auth)
                .body(
                    serde_json::to_string(&ChatStopRequest {
                        chat_id: "chat-1".to_string(),
                        api_protocol: None,
                    })
                    .expect("stop body"),
                )
                .send(),
            http.get(url(&plane, "/control/v1/chats/chat-1/events"))
                .header("Authorization", &auth)
                .send(),
        ];
        for response in requests {
            let response = response.await.expect("request");
            assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
            let body: serde_json::Value = response.json().await.expect("error envelope");
            assert_eq!(body["error"]["code"], "runtime_unavailable");
        }

        plane.handle.shutdown();
    }

    #[tokio::test]
    async fn model_listing_reaches_the_canonical_executor_and_maps_the_failure() {
        let plane = start_plane(true).await;
        let http = reqwest::Client::new();
        let auth = format!("Bearer {}", plane.token);

        // A loopback endpoint that refuses the connection: the route reaches the
        // canonical executor and maps its failure, it never reports the route as
        // unavailable.
        let body = serde_json::to_string(&ListModelsRequest {
            api_protocol: "openai".to_string(),
            api_url: Some("http://127.0.0.1:1/v1".to_string()),
            api_key: Some("test-key".to_string()),
            metadata: None,
        })
        .expect("model body");
        let response = http
            .post(url(&plane, MODELS_LIST_PATH))
            .header("Authorization", &auth)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .expect("model list request");
        assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
        let envelope: serde_json::Value = response.json().await.expect("error envelope");
        assert_eq!(envelope["error"]["code"], "model_list_failed");

        plane.handle.shutdown();
    }

    #[tokio::test]
    async fn chat_requests_are_typed_and_validated() {
        let plane = start_plane(true).await;
        let http = reqwest::Client::new();
        let auth = format!("Bearer {}", plane.token);

        // A body whose chat id disagrees with the route slot is rejected.
        let mismatched = http
            .post(url(&plane, "/control/v1/chats/chat-1/start"))
            .header("Authorization", &auth)
            .body(start_body("chat-2"))
            .send()
            .await
            .expect("mismatched start");
        assert_eq!(mismatched.status(), reqwest::StatusCode::BAD_REQUEST);

        // Empty messages are rejected before any turn starts.
        let empty_messages = serde_json::to_string(&ChatStartRequest {
            provider_id: 1,
            model: "m".to_string(),
            chat_id: "chat-1".to_string(),
            messages: Vec::new(),
            network_enabled: None,
            mcp_enabled: None,
            metadata: None,
        })
        .expect("empty body");
        let response = http
            .post(url(&plane, "/control/v1/chats/chat-1/start"))
            .header("Authorization", &auth)
            .body(empty_messages)
            .send()
            .await
            .expect("empty messages");
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

        // A malformed body is rejected as invalid input.
        let malformed = http
            .post(url(&plane, "/control/v1/chats/chat-1/stop"))
            .header("Authorization", &auth)
            .body("{not json}")
            .send()
            .await
            .expect("malformed stop");
        assert_eq!(malformed.status(), reqwest::StatusCode::BAD_REQUEST);

        plane.handle.shutdown();
    }

    #[tokio::test]
    async fn a_started_turn_is_accepted_and_stop_answers_a_typed_result() {
        let plane = start_plane(true).await;
        let http = reqwest::Client::new();
        let auth = format!("Bearer {}", plane.token);

        // The runtime accepts the turn onto its dispatcher; the provider is only
        // resolved when the spawned turn runs, so no network is required here.
        let started = http
            .post(url(&plane, "/control/v1/chats/chat-1/start"))
            .header("Authorization", &auth)
            .header("Content-Type", "application/json")
            .body(start_body("chat-1"))
            .send()
            .await
            .expect("start turn");
        assert_eq!(started.status(), reqwest::StatusCode::OK);
        let started: ChatStartResponse = started.json().await.expect("start response");
        assert_eq!(started.chat_id, "chat-1");
        assert!(started.accepted);

        let stopped = http
            .post(url(&plane, "/control/v1/chats/chat-1/stop"))
            .header("Authorization", &auth)
            .header("Content-Type", "application/json")
            .body(
                serde_json::to_string(&ChatStopRequest {
                    chat_id: "chat-1".to_string(),
                    api_protocol: Some("openai".to_string()),
                })
                .expect("stop body"),
            )
            .send()
            .await
            .expect("stop turn");
        assert_eq!(stopped.status(), reqwest::StatusCode::OK);
        let stopped: ChatStopResponse = stopped.json().await.expect("stop response");
        assert_eq!(stopped.chat_id, "chat-1");

        plane.handle.shutdown();
    }

    #[tokio::test]
    async fn the_events_stream_relays_a_typed_cancellation() {
        let plane = start_plane(true).await;
        let http = reqwest::Client::new();
        let auth = format!("Bearer {}", plane.token);

        // Subscribe first: the handler registers the per-chat broadcast before it
        // returns the response head, so the later stop cannot race it.
        let stream = http
            .get(url(&plane, "/control/v1/chats/chat-9/events"))
            .header("Authorization", &auth)
            .send()
            .await
            .expect("open events stream");
        assert_eq!(stream.status(), reqwest::StatusCode::OK);
        assert_eq!(
            stream
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("text/event-stream")
        );

        let stop = http
            .post(url(&plane, "/control/v1/chats/chat-9/stop"))
            .header("Authorization", &auth)
            .header("Content-Type", "application/json")
            .body(r#"{"chat_id":"chat-9"}"#)
            .send()
            .await
            .expect("stop the observed chat");
        assert_eq!(stop.status(), reqwest::StatusCode::OK);

        // The stream terminates on the cancellation envelope, so the body is
        // complete and machine-readable.
        let body = stream.text().await.expect("read events stream");
        assert!(body.contains(r#""kind":"cancelled""#), "body was {body}");
        assert!(body.contains(r#""chat_id":"chat-9""#), "body was {body}");

        plane.handle.shutdown();
    }

    /// End-to-end coverage of the client WebView capability bridge (U-7):
    /// registration tied to a live `tauri` lease, a typed SSE work envelope, a
    /// typed result mapped back onto the invoke response, and request/session
    /// ownership plus disconnect cleanup that keep the bridge from becoming a
    /// generic RPC.
    #[cfg(all(test, not(feature = "desktop")))]
    mod client_bridge_tests {
        use super::*;
        use crate::workflow::react::client::http::client_bridge::BRIDGE_SESSION_HEADER;
        use chatspeed_contracts::{
            ClientBridgeCapability, ClientBridgeDeclaration, ClientBridgeWorkEnvelope,
            ClientCapabilityStatus, BRIDGE_PROTOCOL_VERSION, BRIDGE_SCHEMA_VERSION,
        };

        const REGISTER: &str = "/control/v1/client-bridge/register";

        fn bridge_declaration() -> ClientBridgeDeclaration {
            ClientBridgeDeclaration {
                protocol_version: BRIDGE_PROTOCOL_VERSION.to_string(),
                schema_version: BRIDGE_SCHEMA_VERSION.to_string(),
                capabilities: vec![
                    ClientBridgeCapability {
                        name: "web_fetch".to_string(),
                        schema_version: BRIDGE_SCHEMA_VERSION.to_string(),
                    },
                    ClientBridgeCapability {
                        name: "web_search".to_string(),
                        schema_version: BRIDGE_SCHEMA_VERSION.to_string(),
                    },
                ],
            }
        }

        fn registration_body(client_id: &str, lease_id: &str) -> String {
            serde_json::to_string(&chatspeed_contracts::ClientBridgeRegistration {
                client_id: client_id.to_string(),
                lease_id: lease_id.to_string(),
                declaration: bridge_declaration(),
            })
            .expect("serialize registration")
        }

        /// Reads one typed work envelope off a streaming SSE response.
        async fn read_envelope(response: &mut reqwest::Response) -> ClientBridgeWorkEnvelope {
            let mut buffer: Vec<u8> = Vec::new();
            loop {
                if let Some(position) = buffer.windows(2).position(|window| window == b"\n\n") {
                    let frame = String::from_utf8_lossy(&buffer[..position]).to_string();
                    buffer.drain(..position + 2);
                    let mut data = String::new();
                    for line in frame.lines() {
                        if let Some(value) = line.trim_end_matches('\r').strip_prefix("data:") {
                            if !data.is_empty() {
                                data.push('\n');
                            }
                            data.push_str(value.strip_prefix(' ').unwrap_or(value));
                        }
                    }
                    if !data.is_empty() {
                        return serde_json::from_str(&data).expect("bridge work envelope");
                    }
                    continue;
                }
                match response.chunk().await.expect("read chunk") {
                    Some(chunk) => buffer.extend_from_slice(&chunk),
                    None => panic!("bridge stream ended before an envelope arrived"),
                }
            }
        }

        #[tokio::test]
        async fn registration_requires_a_live_tauri_lease() {
            let plane = start_plane_with_leases(
                Arc::new(TestLeases::with_lease("tauri-main", "tauri")),
                false,
            )
            .await;
            let http = reqwest::Client::new();
            let auth = format!("Bearer {}", plane.token);

            // No bearer: rejected before the handler runs.
            let unauthenticated = http
                .post(url(&plane, REGISTER))
                .header("Content-Type", "application/json")
                .body(registration_body("tauri-main", "lease-tauri-main"))
                .send()
                .await
                .expect("unauthenticated register");
            assert_eq!(unauthenticated.status(), reqwest::StatusCode::UNAUTHORIZED);

            // A lease id that does not resolve is unknown.
            let unknown_lease = http
                .post(url(&plane, REGISTER))
                .header("Authorization", &auth)
                .header("Content-Type", "application/json")
                .body(registration_body("tauri-main", "not-the-lease"))
                .send()
                .await
                .expect("unknown lease register");
            assert_eq!(unknown_lease.status(), reqwest::StatusCode::NOT_FOUND);

            // A live lease of a non-tauri kind may not open a bridge.
            let cli = Arc::new(TestLeases::with_lease("cscli-1", "cli"));
            let cli_plane = start_plane_with_leases(cli, false).await;
            let cli_rejected = http
                .post(url(&cli_plane, REGISTER))
                .header("Authorization", format!("Bearer {}", cli_plane.token))
                .header("Content-Type", "application/json")
                .body(registration_body("cscli-1", "lease-cscli-1"))
                .send()
                .await
                .expect("cli register");
            assert_eq!(cli_rejected.status(), reqwest::StatusCode::FORBIDDEN);

            // A valid tauri lease opens a session with an opaque token.
            let registered = http
                .post(url(&plane, REGISTER))
                .header("Authorization", &auth)
                .header("Content-Type", "application/json")
                .body(registration_body("tauri-main", "lease-tauri-main"))
                .send()
                .await
                .expect("valid register");
            assert_eq!(registered.status(), reqwest::StatusCode::OK);
            let session: chatspeed_contracts::ClientBridgeRegistrationResponse =
                registered.json().await.expect("session json");
            assert!(!session.session_id.is_empty());
            assert!(!session.session_token.is_empty());
            assert_eq!(session.protocol_version, BRIDGE_PROTOCOL_VERSION);

            // The live bridge now shows up in the capability registry.
            let listed: serde_json::Value = http
                .get(url(&plane, CLIENT_CAPABILITIES_PATH))
                .header("Authorization", &auth)
                .send()
                .await
                .expect("capability registry")
                .json()
                .await
                .expect("registry json");
            let available = listed["capabilities"]
                .as_array()
                .expect("capabilities")
                .iter()
                .filter(|entry| entry["bridge_declared"] == serde_json::Value::Bool(true))
                .count();
            assert_eq!(available, 2);

            plane.handle.shutdown();
            cli_plane.handle.shutdown();
        }

        #[tokio::test]
        async fn an_unknown_declaration_capability_is_refused() {
            let plane = start_plane_with_leases(
                Arc::new(TestLeases::with_lease("tauri-main", "tauri")),
                false,
            )
            .await;
            let http = reqwest::Client::new();
            let auth = format!("Bearer {}", plane.token);
            let mut declaration = bridge_declaration();
            declaration.capabilities[0].name = "filesystem_read".to_string();
            let body = serde_json::to_string(&chatspeed_contracts::ClientBridgeRegistration {
                client_id: "tauri-main".to_string(),
                lease_id: "lease-tauri-main".to_string(),
                declaration,
            })
            .expect("serialize");
            let rejected = http
                .post(url(&plane, REGISTER))
                .header("Authorization", &auth)
                .header("Content-Type", "application/json")
                .body(body)
                .send()
                .await
                .expect("register with unknown capability");
            assert_eq!(rejected.status(), reqwest::StatusCode::FORBIDDEN);
            plane.handle.shutdown();
        }

        #[tokio::test]
        async fn a_live_bridge_serves_a_typed_invocation_end_to_end() {
            let plane = start_plane_with_leases(
                Arc::new(TestLeases::with_lease("tauri-main", "tauri")),
                false,
            )
            .await;
            let http = reqwest::Client::new();
            let auth = format!("Bearer {}", plane.token);

            let session: chatspeed_contracts::ClientBridgeRegistrationResponse = http
                .post(url(&plane, REGISTER))
                .header("Authorization", &auth)
                .header("Content-Type", "application/json")
                .body(registration_body("tauri-main", "lease-tauri-main"))
                .send()
                .await
                .expect("register")
                .json()
                .await
                .expect("session json");

            let mut stream = http
                .get(url(
                    &plane,
                    &format!("/control/v1/client-bridge/{}/events", session.session_id),
                ))
                .header("Authorization", &auth)
                .header(BRIDGE_SESSION_HEADER, &session.session_token)
                .send()
                .await
                .expect("events stream");
            assert_eq!(stream.status(), reqwest::StatusCode::OK);

            // Dispatch one invocation from another bearer holder; it waits for
            // the bridge to answer.
            let invoke_url = url(&plane, "/control/v1/client-capabilities/web_fetch/invoke");
            let invoke_auth = auth.clone();
            let invoke_token = session.session_token.clone();
            let invoke = tokio::spawn(async move {
                reqwest::Client::new()
                    .post(invoke_url)
                    .header("Authorization", invoke_auth)
                    .header(BRIDGE_SESSION_HEADER, invoke_token)
                    .header("Content-Type", "application/json")
                    .body(r#"{"url":"https://example.com"}"#)
                    .send()
                    .await
                    .expect("invoke web_fetch")
            });

            let envelope = read_envelope(&mut stream).await;
            assert_eq!(envelope.invocation.capability, "web_fetch");
            assert_eq!(envelope.invocation.schema_version, BRIDGE_SCHEMA_VERSION);
            assert_eq!(
                envelope.invocation.arguments["url"],
                serde_json::Value::String("https://example.com".to_string())
            );

            // A result for an unknown request id is rejected.
            let unknown = http
                .post(url(
                    &plane,
                    &format!("/control/v1/client-bridge/{}/result", session.session_id),
                ))
                .header("Authorization", &auth)
                .header(BRIDGE_SESSION_HEADER, &session.session_token)
                .header("Content-Type", "application/json")
                .body(
                    serde_json::json!({
                        "request_id": "not-a-request",
                        "status": "ok",
                        "result": {}
                    })
                    .to_string(),
                )
                .send()
                .await
                .expect("unknown request id");
            assert_eq!(unknown.status(), reqwest::StatusCode::NOT_FOUND);

            // A wrong session credential is rejected.
            let wrong_token = http
                .post(url(
                    &plane,
                    &format!("/control/v1/client-bridge/{}/result", session.session_id),
                ))
                .header("Authorization", &auth)
                .header(BRIDGE_SESSION_HEADER, "not-the-token")
                .header("Content-Type", "application/json")
                .body(
                    serde_json::json!({
                        "request_id": envelope.invocation.request_id,
                        "status": "ok",
                        "result": {}
                    })
                    .to_string(),
                )
                .send()
                .await
                .expect("wrong token result");
            assert_eq!(wrong_token.status(), reqwest::StatusCode::FORBIDDEN);

            // The owning session completes the request.
            let delivered = http
                .post(url(
                    &plane,
                    &format!("/control/v1/client-bridge/{}/result", session.session_id),
                ))
                .header("Authorization", &auth)
                .header(BRIDGE_SESSION_HEADER, &session.session_token)
                .header("Content-Type", "application/json")
                .body(
                    serde_json::json!({
                        "request_id": envelope.invocation.request_id,
                        "status": ClientCapabilityStatus::Ok,
                        "result": {"content": "hello"}
                    })
                    .to_string(),
                )
                .send()
                .await
                .expect("deliver result");
            assert_eq!(delivered.status(), reqwest::StatusCode::NO_CONTENT);

            let invoked = invoke.await.expect("invoke task");
            assert_eq!(invoked.status(), reqwest::StatusCode::OK);
            let invoked_body: serde_json::Value = invoked.json().await.expect("invoke json");
            assert_eq!(invoked_body["status"], "ok");
            assert_eq!(invoked_body["result"]["content"], "hello");

            // Unregistering ends the session; a later events call is refused.
            let unregistered = http
                .post(url(
                    &plane,
                    &format!(
                        "/control/v1/client-bridge/{}/unregister",
                        session.session_id
                    ),
                ))
                .header("Authorization", &auth)
                .header(BRIDGE_SESSION_HEADER, &session.session_token)
                .header("Content-Type", "application/json")
                .body("{}")
                .send()
                .await
                .expect("unregister");
            assert_eq!(unregistered.status(), reqwest::StatusCode::NO_CONTENT);

            let after = http
                .get(url(
                    &plane,
                    &format!("/control/v1/client-bridge/{}/events", session.session_id),
                ))
                .header("Authorization", &auth)
                .header(BRIDGE_SESSION_HEADER, &session.session_token)
                .send()
                .await
                .expect("events after unregister");
            assert_eq!(after.status(), reqwest::StatusCode::FORBIDDEN);

            plane.handle.shutdown();
        }

        #[tokio::test]
        async fn invoking_a_live_bridge_rejects_unknown_arguments() {
            let plane = start_plane_with_leases(
                Arc::new(TestLeases::with_lease("tauri-main", "tauri")),
                false,
            )
            .await;
            let http = reqwest::Client::new();
            let auth = format!("Bearer {}", plane.token);
            http.post(url(&plane, REGISTER))
                .header("Authorization", &auth)
                .header("Content-Type", "application/json")
                .body(registration_body("tauri-main", "lease-tauri-main"))
                .send()
                .await
                .expect("register");
            let missing_bridge_credential = http
                .post(url(
                    &plane,
                    "/control/v1/client-capabilities/web_fetch/invoke",
                ))
                .header("Authorization", &auth)
                .header("Content-Type", "application/json")
                .body(r#"{"url":"https://example.com"}"#)
                .send()
                .await
                .expect("invoke without bridge credential");
            assert_eq!(
                missing_bridge_credential.status(),
                reqwest::StatusCode::FORBIDDEN
            );

            let rejected = http
                .post(url(
                    &plane,
                    "/control/v1/client-capabilities/web_search/invoke",
                ))
                .header("Authorization", &auth)
                .header("Content-Type", "application/json")
                .body(r#"{"query":"rust","limit":5}"#)
                .send()
                .await
                .expect("invoke with unknown argument");
            assert_eq!(rejected.status(), reqwest::StatusCode::BAD_REQUEST);

            let forbidden = http
                .post(url(
                    &plane,
                    "/control/v1/client-capabilities/filesystem_read/invoke",
                ))
                .header("Authorization", &auth)
                .header("Content-Type", "application/json")
                .body("{}")
                .send()
                .await
                .expect("invoke non-web capability");
            assert_eq!(forbidden.status(), reqwest::StatusCode::FORBIDDEN);

            plane.handle.shutdown();
        }
    }
}
