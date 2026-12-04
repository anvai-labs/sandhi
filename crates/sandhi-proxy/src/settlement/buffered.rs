//! Durable HTTP execution ownership and bounded recovery.
use crate::ProxyState;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy)]
pub struct Config {
    capacity: usize,
    accounting_wait: Duration,
    transport_timeout: Duration,
}
impl Default for Config {
    fn default() -> Self {
        Self::new(64, Duration::from_secs(2), Duration::from_secs(120))
            .expect("static durable accounting bounds")
    }
}
impl Config {
    pub fn new(
        capacity: usize,
        accounting_wait: Duration,
        transport_timeout: Duration,
    ) -> Result<Self, &'static str> {
        if capacity == 0
            || capacity > 1024
            || accounting_wait.is_zero()
            || accounting_wait > Duration::from_secs(30)
            || transport_timeout.is_zero()
            || transport_timeout > Duration::from_secs(600)
        {
            return Err("invalid buffered accounting bounds");
        }
        Ok(Self {
            capacity,
            accounting_wait,
            transport_timeout,
        })
    }
}
pub fn enable(state: &Arc<ProxyState>, config: Config) -> Result<(), &'static str> {
    let config = Config::new(
        config.capacity,
        config.accounting_wait,
        config.transport_timeout,
    )?;
    let native_references = open_reference_store(state)?;
    state
        .buffered_accounting
        .set(Arc::new(Buffered {
            native_references,
            native_reference_slots: Arc::new(tokio::sync::Semaphore::new(4)),
            jobs: Jobs::for_proxy(state, config.capacity, config.accounting_wait),
            config,
            recovery: Mutex::new(Recovery::default()),
        }))
        .map_err(|_| "tracked accounting already enabled")
}

use super::{
    admission::{AdmissionOutcome, PreparedAdmission},
    jobs::{Jobs, Obligation, Outcome, Work},
    AuthorizedExecution, DispatchAttempt,
};
use crate::{
    codec::IngressDialect, complete_response, dialect_label, ingress_error, metrics,
    stream_response, transparent_complete_response, transparent_stream_response, AdmissionPermit,
    RequestAccounting,
};
use axum::{body::Bytes, http::StatusCode, response::Response};
use sandhi_core::ChatRequestV1;
use sandhi_providers::ProviderHandle;
use sandhi_store::ledger::evidence::{RecoveryCursor, RecoveryState, ScopeCursor};
use sandhi_store::DynReferenceStore;
use std::sync::Mutex;

pub(crate) struct Accounting {
    pub obligation: Obligation,
    pub execution: AuthorizedExecution,
    pub wait: Duration,
    pub cache_read_weight_bp: u32,
    pub attempts: super::attempts::Observer,
}
/// How long a converged verdict stays valid without another pass completing.
///
/// The 60 s maintenance sweep holds the ledger mutex for its whole walk, and a
/// 1 s recovery tick colliding with it is routine (deferred, not failed). A
/// verdict must ride that out, plus the pass duration that follows. Three
/// sweep periods is generous for both; a ledger that stays busy longer than
/// this is an outage, not contention, and readiness must say so.
const RECOVERY_VERDICT_STALE_AFTER: Duration = Duration::from_secs(180);

#[derive(Default)]
struct Recovery {
    scopes: Option<ScopeCursor>,
    current: Option<String>,
    page: Option<RecoveryCursor>,
    retained_after: Option<u64>,
    complete: bool,
    unresolved: usize,
    /// The instant the LAST COMPLETED full inventory pass ended with nothing
    /// unresolved. Stays set while the next pass walks (readiness must not
    /// flap because a pass is merely in flight) and across a tick deferred by
    /// routine ledger contention. Cleared when a pass FAILS; re-derived (set or
    /// cleared) when a pass completes, counting the unresolved rows it saw;
    /// and expires under `RECOVERY_VERDICT_STALE_AFTER` so a stuck ledger
    /// cannot vouch forever.
    converged: Option<std::time::Instant>,
}
pub(crate) struct Buffered {
    native_references: Arc<dyn DynReferenceStore>,
    native_reference_slots: Arc<tokio::sync::Semaphore>,
    config: Config,
    jobs: Jobs,
    recovery: Mutex<Recovery>,
}

pub(crate) fn recovery_degraded(state: &ProxyState) -> bool {
    let Some(owner) = state.buffered_accounting.get() else {
        return true;
    };
    let Ok(cursor) = owner.recovery.try_lock() else {
        return true;
    };
    // The verdict of the last COMPLETED pass, not `complete`: a pass in flight
    // must not flap readiness. It must also be fresh — no pass completing for
    // RECOVERY_VERDICT_STALE_AFTER means the ledger is stuck, not busy.
    cursor
        .converged
        .is_none_or(|earned| earned.elapsed() >= RECOVERY_VERDICT_STALE_AFTER)
        || cursor.unresolved != 0
        || owner.jobs.retained() != 0
}

pub(crate) fn reference_authority(
    state: &ProxyState,
) -> Option<(Arc<dyn DynReferenceStore>, Arc<tokio::sync::Semaphore>)> {
    state.buffered_accounting.get().map(|owner| {
        (
            owner.native_references.clone(),
            owner.native_reference_slots.clone(),
        )
    })
}

/// Proof work shares one conservative absolute request budget selected before
/// authorization; frames and storage retries cannot extend source/delivery bounds.
pub(crate) fn proof_deadline(
    state: &ProxyState,
    started: std::time::Instant,
    buffered: Option<Duration>,
    streaming: Option<crate::deadlines::StreamLimits>,
    wants_stream: bool,
) -> Result<std::time::Instant, &'static str> {
    let owner = state
        .buffered_accounting
        .get()
        .ok_or("durable execution owner unavailable")?;
    let transport = if wants_stream {
        streaming
            .ok_or("bounded streaming policy required")?
            .dispatch_duration()
    } else {
        buffered.unwrap_or(owner.config.transport_timeout)
    };
    started
        .checked_add(transport + owner.config.accounting_wait * 3)
        .ok_or("invalid proof deadline")
}

pub fn retained(state: &ProxyState) -> usize {
    state
        .buffered_accounting
        .get()
        .map_or(0, |owner| owner.jobs.retained())
}

pub(crate) fn accounting_error(dialect: IngressDialect, request_id: &str) -> Response {
    let mut response = ingress_error(
        dialect,
        StatusCode::BAD_GATEWAY,
        "accounting unresolved; upstream may have completed; do not automatically retry",
    );
    response.headers_mut().insert(
        "x-sandhi-request-id",
        request_id.parse().expect("generated identity"),
    );
    no_automatic_retry(response)
}

/// Open the native-reference registry on the enforcement ledger's backend: the original
/// single file-backed ledger opens its file-backed store; the Postgres whole-store ledger
/// (ADR-0049) uses the PG reference registry wired at startup. No caller-selected second
/// database on either arm.
fn open_reference_store(state: &ProxyState) -> Result<Arc<dyn DynReferenceStore>, &'static str> {
    #[cfg(feature = "postgres")]
    if matches!(
        &*state.ledger.lock().expect("ledger poisoned"),
        crate::ledger::ProxyLedger::Postgres(_)
    ) {
        return state
            .postgres_native_references
            .clone()
            .ok_or("durable execution requires native reference storage on its ledger backend");
    }
    let guard = state.ledger.lock().expect("ledger poisoned");
    let store = match &*guard {
        crate::ledger::ProxyLedger::Durable(ledger) => ledger
            .open_native_reference_store()
            .map_err(|_| {
                "durable execution requires native reference storage on its original single file-backed ledger"
            })?,
        _ => {
            return Err(
                "durable execution requires native reference storage on its original single file-backed ledger",
            )
        }
    };
    drop(guard);
    Ok(Arc::new(store))
}

/// OpenAI/Anthropic SDKs consult this header before their status-based retry
/// policy. JSON advice alone cannot prevent a second, possibly billed request.
pub(crate) fn no_automatic_retry(mut response: Response) -> Response {
    response.headers_mut().insert(
        "x-should-retry",
        axum::http::HeaderValue::from_static("false"),
    );
    response
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    state: Arc<ProxyState>,
    owner: Arc<Buffered>,
    provider: ProviderHandle,
    selection: super::Selection,
    request: ChatRequestV1,
    body: Bytes,
    dialect: IngressDialect,
    permit: Arc<AdmissionPermit>,
    wants_stream: bool,
    transparent_eligible: bool,
    scope: String,
    ceiling: u64,
    _effective_max: u64,
    input_len: usize,
    upstream_scope: String,
    configured_deadline: Option<Duration>,
    streaming_limits: Option<crate::deadlines::StreamLimits>,
) -> Response {
    let plaintext = matches!(
        dialect,
        IngressDialect::Completions | IngressDialect::Embeddings
    );
    // Both leases are admitted together after validation. A refusal here owns no
    // reservation, and no unknown dispatch can later be released by an RAII back leg.
    if (wants_stream && (streaming_limits.is_none() || !provider.supports_owned_streaming()))
        || !matches!(
            dialect,
            IngressDialect::OpenAi
                | IngressDialect::Anthropic
                | IngressDialect::Responses
                | IngressDialect::Gemini
                | IngressDialect::Completions
                | IngressDialect::Embeddings
        )
        || !provider.supports_owned_buffered()
        || request.metadata.idempotency_key.is_some()
        || request.max_output_tokens.is_none()
    {
        return ingress_error(dialect, StatusCode::BAD_REQUEST,
            "durable execution requires a qualified retry-free backend, synchronous operation, bounded streaming, explicit or operator-default output limit, and no idempotency key; plaintext operations require native OpenAI transport");
    }
    let preflight = if plaintext {
        if provider.family() != sandhi_providers::ProviderFamily::OpenAiCompat
            || !transparent_eligible
            || provider.raw_forwarder().is_none()
            || !provider.permits_model(&request.model)
            || (wants_stream
                && provider.source_usage_convention()
                    != Ok(sandhi_core::UsageConventionV1::ChatStandard))
        {
            Err(sandhi_providers::ProviderError::InvalidRequest(
                "plaintext operation requires a qualified native OpenAI transport".into(),
            ))
        } else {
            provider.preflight_request(&request)
        }
    } else if wants_stream {
        provider.preflight_owned_streaming(&request)
    } else {
        provider.preflight_owned_buffered(&request)
    };
    if preflight.is_err() {
        return ingress_error(
            dialect,
            StatusCode::BAD_REQUEST,
            "tracked operation failed backend preflight",
        );
    }
    let transport = if wants_stream {
        streaming_limits
            .expect("validated streaming policy")
            .dispatch_duration()
    } else {
        configured_deadline.unwrap_or(owner.config.transport_timeout)
    };
    if !wants_stream && transport > Duration::from_secs(600) {
        return ingress_error(
            dialect,
            StatusCode::BAD_REQUEST,
            "tracked transport deadline exceeds 600 seconds",
        );
    }
    let transparent = transparent_eligible;
    let context = match selection.freeze(
        &state,
        &provider,
        &request,
        super::context::Surface {
            dialect,
            streaming: wants_stream,
            transparent,
            streaming_limits,
            buffered_deadline: Some(transport),
        },
        &upstream_scope,
    ) {
        Ok(context) => context,
        Err(message) => return ingress_error(dialect, StatusCode::BAD_REQUEST, message),
    };
    // Selection telemetry is independent of admission, dispatch and settlement evidence.
    tracing::debug!(
        provider = provider.slug(),
        model = %request.model,
        plane = if transparent { "transparent" } else { "translation" },
        stream = wants_stream,
        "plane selected"
    );
    let cache_read_weight_bp = context.accounting_policy.cache_read_weight.basis_points();
    let mut accounting = RequestAccounting::new(
        state.clone(),
        scope.clone(),
        None,
        provider.slug().into(),
        &request,
        dialect_label(dialect),
        if transparent {
            metrics::Plane::Transparent
        } else {
            metrics::Plane::Translation
        },
    );
    accounting.input_len = input_len;
    accounting.routing = selection.routing;
    if wants_stream {
        accounting.stream_body_lifetime = Some(
            streaming_limits
                .expect("validated streaming policy")
                .body_lifetime(),
        );
    }
    accounting.finalized = true; // no event for refused or unknown admission
    let request_id = accounting.request_id.clone();
    let mut obligation = match owner.jobs.obligation() {
        Ok(owned) => owned,
        Err(_) => {
            return ingress_error(
                dialect,
                StatusCode::SERVICE_UNAVAILABLE,
                "tracked accounting capacity unavailable",
            )
        }
    };
    let wait = owner.config.accounting_wait;
    let task_id = request_id.clone();
    // The owner and admission permit move before the first await; disconnects do
    // not cancel an admission, provider call, terminal capture or settlement.
    let task = tokio::spawn(async move {
        let prepared = PreparedAdmission::new(
            task_id.clone(),
            scope,
            ceiling,
            // The liability window never outlives the documented reservation TTL
            // (ceiling + headroom ≤ TTL); a max-ceiling stream fits because the
            // body owner checks remaining lease ≥ body + headroom after setup.
            time::Duration::seconds((transport + wait * 3).as_secs() as i64 + 60)
                .min(time::Duration::seconds(crate::ledger::RESERVATION_TTL_SECS)),
            100_000,
        )
        .expect("validated generated admission")
        .with_context(context)
        .expect("validated frozen execution context");
        let Ok(ticket) = obligation.admit(prepared) else {
            return accounting_error(dialect, &task_id);
        };
        let wait_started = std::time::Instant::now();
        if tokio::time::timeout(wait, ticket.wait()).await.is_err() {
            ticket.warn_timeout(&task_id, wait, wait_started);
            return accounting_error(dialect, &task_id);
        }
        let pending = match ticket.take() {
            Some(AdmissionOutcome::Prepared(pending)) => pending,
            Some(AdmissionOutcome::Denied { .. }) => {
                state.metrics.record_denied("block");
                return ingress_error(dialect, StatusCode::TOO_MANY_REQUESTS, "budget exhausted");
            }
            outcome => {
                let reason = match outcome {
                    Some(AdmissionOutcome::Failed { failure, .. }) => failure.diagnostic_code(),
                    _ => "missing_or_interrupted_result",
                };
                tracing::warn!(request_id = %task_id, reason, "tracked admission unresolved");
                return accounting_error(dialect, &task_id);
            }
        };
        let ticket = match obligation.submit(Work::Authorize(pending)) {
            Ok(ticket) => ticket,
            Err(rejected) => {
                // Only a scheduling refusal before authorization can prove no send.
                if let Work::Authorize(pending) = rejected.work {
                    if let Ok(ticket) = obligation.submit(Work::Close(pending)) {
                        let wait_started = std::time::Instant::now();
                        if tokio::time::timeout(wait, ticket.wait()).await.is_ok() {
                            let _ = ticket.take();
                        } else {
                            ticket.warn_timeout(&task_id, "pre_dispatch_close", wait, wait_started);
                        }
                    }
                }
                return accounting_error(dialect, &task_id);
            }
        };
        let wait_started = std::time::Instant::now();
        if tokio::time::timeout(wait, ticket.wait()).await.is_err() {
            ticket.warn_timeout(&task_id, "dispatch_authorization", wait, wait_started);
            return accounting_error(dialect, &task_id);
        }
        let execution = match ticket.take() {
            Some(Outcome::Dispatch(DispatchAttempt::Authorized(execution))) => execution,
            outcome => {
                let reason = match outcome {
                    Some(Outcome::Dispatch(DispatchAttempt::Unresolved { failure, .. })) => {
                        failure.diagnostic_code()
                    }
                    _ => "missing_or_uncertain_authorization",
                };
                tracing::warn!(request_id = %task_id, reason, "tracked dispatch authorization unresolved");
                return accounting_error(dialect, &task_id);
            }
        };
        // Authorizing SQLite work can cross cutoff. Do not dispatch a late permit
        // or pretend the durable MayHaveDispatched fence can be rolled back.
        let Some(operation) = state.lifecycle.try_operation() else {
            return accounting_error(dialect, &task_id);
        };
        accounting.reservation = Some(execution.intent().reservation.clone());
        // The upstream reservation belongs to the durable execution linkage;
        // canonical terminal settlement/recovery handles both in one transaction.
        accounting.upstream_scope = Some(upstream_scope);
        accounting.operation = Some(operation);
        let attempts = match super::attempts::Observer::new(&execution) {
            Ok(attempts) => attempts,
            Err(reason) => {
                tracing::warn!(request_id = %task_id, reason, "tracked attempt setup unresolved");
                return accounting_error(dialect, &task_id);
            }
        };
        accounting.owned = Some(Accounting {
            obligation,
            execution,
            wait,
            cache_read_weight_bp,
            attempts,
        });
        accounting.finalized = false;
        let full_error_detail = state.error_detail_full;
        let gemini = (provider.family() == sandhi_providers::ProviderFamily::Gemini).then(|| {
            crate::GeminiRoute {
                model: request.model.clone(),
                stream: wants_stream,
            }
        });
        let dispatch = async move {
            if wants_stream && transparent {
                transparent_stream_response(
                    provider,
                    body,
                    request.metadata.session_id.clone(),
                    dialect,
                    accounting,
                    full_error_detail,
                    gemini,
                    permit,
                )
                .await
            } else if wants_stream {
                stream_response(
                    provider,
                    request,
                    dialect,
                    accounting,
                    full_error_detail,
                    permit,
                )
                .await
            } else if transparent {
                transparent_complete_response(
                    provider,
                    body,
                    request.metadata.session_id.clone(),
                    dialect,
                    accounting,
                    full_error_detail,
                    gemini,
                    permit,
                )
                .await
            } else {
                complete_response(
                    provider,
                    request,
                    dialect,
                    accounting,
                    full_error_detail,
                    permit,
                )
                .await
            }
        };
        // Tokio task-local transport policies do not propagate through spawn.
        if wants_stream {
            streaming_limits
                .expect("validated streaming policy")
                .transport()
                .scope(dispatch)
                .await
        } else {
            sandhi_providers::BufferedDeadline::new(transport)
                .scope(dispatch)
                .await
        }
    });
    let mut response = match tokio::time::timeout(transport + wait * 3, task).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            tracing::warn!(request_id = %request_id, reason = "owner_task_failed", cancelled = error.is_cancelled(), panicked = error.is_panic(), "tracked response owner unresolved");
            accounting_error(dialect, &request_id)
        }
        Err(_) => {
            tracing::warn!(request_id = %request_id, reason = "owner_wait_timeout", "tracked response owner unresolved");
            accounting_error(dialect, &request_id)
        }
    };
    response.headers_mut().insert(
        "x-sandhi-request-id",
        request_id.parse().expect("generated identity"),
    );
    response
}

/// One bounded recovery slice. Only canonical ready records can settle; no inference
/// or usage-event replay. Dropping this waiter does not cancel the blocking work.
pub async fn recover(state: Arc<ProxyState>) -> Result<usize, &'static str> {
    let state_for_err = state.clone();
    recover_inner(state, false).await.inspect_err(|reason| {
        // A failed pass cannot vouch for the inventory: drop the previous
        // pass's converged verdict until a pass completes again. Routine
        // ledger contention is NOT a failed pass — the tick loop already
        // classifies it as deferred (see serving.rs) — so the verdict
        // survives it; RECOVERY_VERDICT_STALE_AFTER bounds how long a ledger
        // that never frees up can keep vouching.
        if *reason == "ledger_busy_contention" {
            return;
        }
        if let Some(owner) = state_for_err.buffered_accounting.get() {
            if let Ok(mut cursor) = owner.recovery.try_lock() {
                cursor.converged = None;
            }
        }
    })
}

/// Final bounded inventory after all admitted operations drain. A partial sweep,
/// unresolved durable row or retained owner is incomplete, even with zero workers.
/// The original shutdown deadline is never extended; SQLite work may outlive this
/// waiter, so standalone uses its process watchdog for the actual termination bound.
pub async fn finish_shutdown(state: Arc<ProxyState>) -> Result<bool, &'static str> {
    if state.buffered_accounting.get().is_none() {
        return Ok(true);
    }
    if state.lifecycle.is_running() || state.lifecycle.active_operations() != 0 {
        return Err("accounting has not drained");
    }
    let deadline = state.lifecycle.deadline().ok_or("shutdown not started")?;
    tokio::time::timeout_at(deadline.into(), recover_inner(state.clone(), true))
        .await
        .map_err(|_| "accounting shutdown deadline exceeded")??;
    let owner = state.buffered_accounting.get().expect("enabled");
    let cursor = owner
        .recovery
        .try_lock()
        .map_err(|_| "recovery still active")?;
    Ok(cursor.complete && cursor.unresolved == 0 && owner.jobs.retained() == 0)
}

async fn recover_inner(state: Arc<ProxyState>, shutdown: bool) -> Result<usize, &'static str> {
    let Some(owner) = state.buffered_accounting.get().cloned() else {
        return Ok(0);
    };
    let operation = if shutdown {
        None
    } else {
        Some(state.lifecycle.try_operation().ok_or("accounting closed")?)
    };
    tokio::task::spawn_blocking(move || {
        let _operation = operation;
        let mut cursor = owner
            .recovery
            .try_lock()
            .map_err(|_| "recovery already running")?;
        if shutdown {
            *cursor = Recovery::default();
        }
        if cursor.current.is_none() && cursor.scopes.is_none() {
            cursor.unresolved = 0;
            // A fresh full pass starts: the previous pass's verdict stays valid
            // until this one finishes and re-derives it.
        }
        cursor.complete = false;
        let started = std::time::Instant::now();
        let mut settled = 0;
        for _ in 0..8 {
            if started.elapsed() >= Duration::from_secs(1)
                || (!shutdown && !state.lifecycle.is_running())
                || state
                    .lifecycle
                    .remaining()
                    .is_some_and(|left| left.is_zero())
            {
                break;
            }
            owner.jobs.retry_retained(&mut cursor.retained_after);
            let result = super::with_durable_ledger(&state.ledger, |ledger| {
                if cursor.current.is_none() {
                    let inventory = ledger.recovery_scopes_durable(cursor.scopes.as_ref(), 1)?;
                    cursor.scopes = inventory.next;
                    cursor.current = inventory.scopes.into_iter().next();
                }
                let Some(scope) = cursor.current.clone() else {
                    return Ok(0);
                };
                let page = ledger.recovery_page_durable(&scope, cursor.page.as_ref(), 32)?;
                let mut count = 0;
                for entry in page.entries {
                    if matches!(entry.state, RecoveryState::ReadyToSettle) {
                        ledger.settle_terminal_durable(&scope, &entry.execution_id)?;
                        count += 1;
                    } else if !matches!(
                        entry.state,
                        RecoveryState::Settled(_)
                            | RecoveryState::ClosedBeforeDispatch(_)
                            | RecoveryState::ReleasedAfterRetention
                            | RecoveryState::SettledReceiptUnverified
                    ) {
                        cursor.unresolved += 1;
                    }
                }
                cursor.page = page.next;
                if cursor.page.is_none() {
                    cursor.current = None;
                }
                Ok(count)
            })
            .map_err(|failure| match failure {
                // The 60 s maintenance sweep holds the ledger mutex; a recovery tick
                // colliding with it is expected contention, not unresolved accounting.
                // Keep the code distinct so the supervisor can stay quiet about it.
                super::Failure::LedgerBusy => "ledger_busy_contention",
                _ => "durable_accounting_recovery_unresolved",
            })?;
            settled += result;
            if cursor.current.is_none() && cursor.scopes.is_none() {
                cursor.complete = true;
                // The pass's own verdict: the unresolved count it accumulated.
                cursor.converged = (cursor.unresolved == 0).then(std::time::Instant::now);
                break;
            }
        }
        Ok(settled)
    })
    .await
    .map_err(|_| "accounting worker interrupted")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProxyLedger;
    use sandhi_core::{InMemorySink, KeyStore};
    use std::collections::HashMap;

    fn state() -> (Arc<ProxyState>, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let state = Arc::new(ProxyState::new(
            KeyStore::new(),
            ProxyLedger::durable(directory.path().join("recovery.db").to_str().unwrap(), 1)
                .unwrap(),
            Arc::new(InMemorySink::new()),
            HashMap::new(),
            None,
        ));
        (state, directory)
    }

    async fn converged_state() -> (Arc<ProxyState>, tempfile::TempDir) {
        let (state, directory) = state();
        enable(&state, Config::default()).unwrap();
        recover(state.clone()).await.unwrap();
        assert!(!recovery_degraded(&state), "fixture must start converged");
        (state, directory)
    }

    /// Readiness reads the LAST COMPLETED pass's verdict, never `complete`:
    /// once converged, a pass merely being in flight (cursor mid-walk, lock
    /// released between slices) must not flap `/readyz` to 503.
    #[tokio::test]
    async fn gate_reads_the_last_completed_pass_not_the_one_in_flight() {
        let (state, _directory) = converged_state().await;
        let owner = state.buffered_accounting.get().expect("enabled");
        {
            let mut cursor = owner.recovery.lock().unwrap();
            assert!(cursor.complete, "an empty inventory completes in one slice");
            cursor.complete = false;
            cursor.current = Some("vk:in-flight".into());
        }
        assert!(
            !recovery_degraded(&state),
            "a pass in flight must not flap readiness"
        );
    }

    /// A verdict cannot vouch forever: with no pass completing within the
    /// staleness bound (a ledger that never frees up), readiness goes 503.
    #[tokio::test]
    async fn verdict_expires_when_no_pass_completes() {
        let (state, _directory) = converged_state().await;
        let owner = state.buffered_accounting.get().expect("enabled");
        owner.recovery.lock().unwrap().converged =
            Some(std::time::Instant::now() - RECOVERY_VERDICT_STALE_AFTER);
        assert!(
            recovery_degraded(&state),
            "a stale verdict must degrade readiness"
        );
    }

    /// The 60 s maintenance sweep holds the ledger; a recovery tick that
    /// collides with it is DEFERRED, not failed (serving.rs already classifies
    /// it so). The previous pass's verdict must survive the collision — the
    /// production shape is a quiet edge going 503 for a pass-length burst
    /// every minute otherwise.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // Deliberately hold the ledger like the sweep does.
    async fn routine_ledger_contention_defers_the_tick_without_dropping_the_verdict() {
        let (state, _directory) = converged_state().await;
        let sweep_holds_the_ledger = state.ledger.lock().unwrap();
        let outcome = recover(state.clone()).await;
        assert_eq!(outcome, Err("ledger_busy_contention"));
        drop(sweep_holds_the_ledger);
        let owner = state.buffered_accounting.get().expect("enabled");
        assert!(
            owner.recovery.lock().unwrap().converged.is_some(),
            "a deferred tick must not clear the verdict"
        );
        assert!(
            !recovery_degraded(&state),
            "readiness must hold across routine contention"
        );
    }

    /// Any OTHER pass failure is fail-visible: it clears the verdict until a
    /// pass completes again.
    #[tokio::test]
    async fn failed_pass_clears_the_verdict() {
        let (state, _directory) = converged_state().await;
        // Draining closes the accounting operation guard, so the slice fails
        // before touching the ledger — a non-contention failure.
        state.lifecycle.begin_quiesce(Duration::from_secs(2));
        let outcome = recover(state.clone()).await;
        assert_eq!(outcome, Err("accounting closed"));
        let owner = state.buffered_accounting.get().expect("enabled");
        assert!(
            owner.recovery.lock().unwrap().converged.is_none(),
            "a failed pass must clear the verdict"
        );
    }
}
