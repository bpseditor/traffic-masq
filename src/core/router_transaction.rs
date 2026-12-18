pub use traffic_masq_protocol::CoordinatorStatus;

mod apply;
mod degraded;
mod repair;
mod rollback;
mod scope;
mod startup;

pub(crate) use degraded::RollbackDegraded;

use crate::core::mutation::NetworkMutationGate;
use crate::core::recovery_control;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::{watch, Mutex, OwnedMutexGuard};

use crate::core::override_manager::RuntimeOverrideManager;
use crate::core::provisioning_secret_transaction::ProvisioningSecretTransactionStore;
use crate::core::router::{
    RouterApplyError, RouterDesired, RouterManager, RouterPlan, RouterSnapshot,
};
use crate::core::router_candidate::RouterCandidate;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ObservationFingerprint([u8; 32]);

impl ObservationFingerprint {
    fn of(snapshot: &RouterSnapshot) -> Result<Self> {
        let canonical = serde_json::to_vec(snapshot)
            .context("failed to serialize router snapshot for plan fingerprinting")?;
        Ok(Self(Sha256::digest(canonical).into()))
    }
}

pub struct TransactionPlan {
    candidate: RouterCandidate,
    plan: RouterPlan,
    fingerprint: ObservationFingerprint,
}

impl TransactionPlan {
    pub fn candidate(&self) -> &RouterCandidate {
        &self.candidate
    }

    /// Return the plan already built by the coordinator.
    pub(crate) fn observation_fingerprint(&self) -> String {
        self.fingerprint
            .0
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    pub fn plan(&self) -> &RouterPlan {
        &self.plan
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CoordinatorConflict {
    #[error(
        "a router transaction is already pending; commit or roll it back before starting a new one"
    )]
    TransactionPending,
    #[error(
        "a previous router rollback failed and left the coordinator in recovery state; \
         resolve it before starting a new transaction"
    )]
    RollbackRecoveryRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("router plan is stale: the observed system state changed since the plan was built")]
pub struct StalePlanError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("no router transaction is pending")]
pub struct NoPendingTransactionError;

#[derive(Debug, thiserror::Error)]
#[error("Recovery blocked: {0}")]
pub(crate) struct RecoveryConflict(String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinatorView {
    pub confirmation_deadline: Option<tokio::time::Instant>,
    pub phase: RouterPhase,
    /// A failed commit write whose durable outcome cannot yet be proved.
    pub commit_uncertainty: Option<String>,
    /// Recovery completed, but its durable journal receipt still needs removal.
    pub cleanup_pending: bool,
    pub token: Option<String>,
    pub rollback_failures: Vec<String>,
    /// Resources an ended transaction could not restore. They do not block
    /// other work; committed intent is being repaired.
    pub degraded: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouterPhase {
    Idle,
    Pending,
    RollbackRequired,
    RecoveryRequired,
}

impl CoordinatorView {
    /// Preserve the wire status while keeping transaction and recovery state separate.
    pub fn status(&self) -> CoordinatorStatus {
        if self.commit_uncertainty.is_some() {
            return CoordinatorStatus::CommitIndeterminate;
        }
        match self.phase {
            RouterPhase::Idle if self.cleanup_pending => {
                CoordinatorStatus::RecoveredButJournalCleanupPending
            }
            RouterPhase::Idle => CoordinatorStatus::Idle,
            RouterPhase::Pending => CoordinatorStatus::Pending,
            RouterPhase::RollbackRequired => CoordinatorStatus::RollbackFailed,
            RouterPhase::RecoveryRequired => CoordinatorStatus::RecoveryRequired,
        }
    }

    /// Include the commit diagnostic in the legacy API failure list.
    pub fn failures(&self) -> Vec<String> {
        self.commit_uncertainty
            .as_ref()
            .map(|error| vec![error.clone()])
            .unwrap_or_else(|| self.rollback_failures.clone())
    }
}

#[derive(Debug, Clone)]
pub struct RollbackFailure {
    pub token: String,
    pub candidate: RouterCandidate,
    pub snapshot: RouterSnapshot,
    pub failures: Vec<String>,
    /// Startup ownership reconstruction that must succeed before any rollback.
    pub recovery_desired: Option<RouterDesired>,
}

#[derive(Debug, Clone)]
struct PendingTransaction {
    token: String,
    confirmation_deadline: Option<tokio::time::Instant>,
    candidate: RouterCandidate,
    snapshot: RouterSnapshot,
}

#[allow(clippy::large_enum_variant)] // Avoid changing transaction state ownership solely to shrink the enum.
enum CoordinatorState {
    Idle,
    Pending(PendingTransaction),
    RollbackFailed(RollbackFailure),
}

struct ApplyRegistration {
    // On cancellation, record interruption before releasing state ownership.
    preparation: Result<recovery_control::ApplyGuard>,
    state: OwnedMutexGuard<CoordinatorState>,
}

/// How an ended rollback left the router.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RollbackOutcome {
    pub(crate) sharing_deferred: bool,
    /// Empty when the whole snapshot was restored.
    pub(crate) unresolved: Vec<String>,
}

impl RollbackOutcome {
    /// For callers that promise a complete restoration.
    fn complete(self) -> Result<()> {
        if self.unresolved.is_empty() {
            Ok(())
        } else {
            Err(RollbackDegraded(self.unresolved).into())
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RollbackTrigger {
    ForceCancel,
    Manual,
    Timeout,
    Startup,
    Shutdown,
    AdministrativeShutdown,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct TransactionJournal {
    version: u32,
    base_revision: u64,
    token: String,
    snapshot: RouterSnapshot,
    /// The state that may have been partially applied when the process died.
    current_desired: RouterDesired,
}

struct Inner {
    manager: RouterManager,
    overrides: RuntimeOverrideManager,
    rollback_timeout: Duration,
    state: Arc<Mutex<CoordinatorState>>,
    // Published synchronously with every state transition. Readers never wait
    // for the operation owner while it performs runtime or storage I/O.
    observation: StdRwLock<CoordinatorView>,
    journal: std::path::PathBuf,
    token_counter: AtomicU64,
    timer_epoch: AtomicU64,
    timeout_mutation_gate: StdRwLock<Option<Arc<NetworkMutationGate>>>,
    idle_epoch: watch::Sender<u64>,
    last_applied_revision: StdRwLock<Option<u64>>,
    /// Hooks left unresolved by the current restoration. `None` until its
    /// prerequisites hold, empty while hooks are running.
    restoration: StdMutex<Option<Vec<String>>>,
    degraded: StdMutex<Option<degraded::Degraded>>,
}

/// Router mutations are internal to the control service and daemon lifecycle.
/// Callers must hold the shared gate's exclusive runtime reservation before
/// invoking mutation methods; API calls also hold admission. The coordinator's
/// mutex only serializes its own state. Timeout rollback acquires execution itself.
///
/// Cancellation of apply preserves a recovery token and requires explicit
/// rollback; unlike interface apply, it does not spawn background compensation.
///
/// ```compile_fail
/// use traffic_masq::core::router_transaction::{RouterTransactionCoordinator, TransactionPlan};
/// async fn bypass_control(coordinator: &RouterTransactionCoordinator, plan: TransactionPlan) {
///     coordinator.apply(plan).await.unwrap();
/// }
/// ```
#[derive(Clone)]
pub struct RouterTransactionCoordinator {
    inner: Arc<Inner>,
}

impl RouterTransactionCoordinator {
    pub fn recovery(&self) -> &crate::core::recovery::RecoveryState {
        self.inner.overrides.recovery()
    }

    pub fn new(
        manager: RouterManager,
        overrides: RuntimeOverrideManager,
        rollback_timeout: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                journal: overrides.path().with_file_name("router-transaction.json"),
                manager,
                overrides,
                rollback_timeout,
                state: Arc::new(Mutex::new(CoordinatorState::Idle)),
                observation: StdRwLock::new(Self::observe(&CoordinatorState::Idle)),
                token_counter: AtomicU64::new(0),
                timer_epoch: AtomicU64::new(0),
                timeout_mutation_gate: StdRwLock::new(None),
                idle_epoch: watch::channel(0).0,
                last_applied_revision: StdRwLock::new(None),
                restoration: StdMutex::new(None),
                degraded: StdMutex::new(None),
            }),
        }
    }

    /// Historical verification within this process, not proof of current
    /// health. Offline cleanup does not claim a newly applied revision.
    pub fn last_applied_revision(&self) -> Option<u64> {
        *self
            .inner
            .last_applied_revision
            .read()
            .expect("applied revision lock")
    }

    fn record_applied_revision(&self, revision: u64) {
        *self
            .inner
            .last_applied_revision
            .write()
            .expect("applied revision lock") = Some(revision);
    }

    /// Gate used by the automatic timeout rollback. API-driven router
    /// operations are already serialized by ControlService; the timer is the
    /// one mutation path that otherwise has no request-level guard.
    pub(crate) fn set_timeout_mutation_gate(&self, gate: Arc<NetworkMutationGate>) {
        *self
            .inner
            .timeout_mutation_gate
            .write()
            .expect("router timeout mutation-gate lock poisoned") = Some(gate);
    }

    /// Capture the observed router fingerprint and build a plan for a validated candidate.
    pub async fn plan(&self, candidate: RouterCandidate) -> Result<TransactionPlan> {
        let snapshot = self.inner.manager.snapshot_for(candidate.desired()).await?;
        let fingerprint = ObservationFingerprint::of(&snapshot)?;
        let plan = self.inner.manager.plan(candidate.desired().clone()).await?;
        Ok(TransactionPlan {
            candidate,
            plan,
            fingerprint,
        })
    }

    fn state_root(&self) -> &std::path::Path {
        self.inner.journal.parent().expect("state directory")
    }

    pub(crate) fn manager(&self) -> RouterManager {
        self.inner.manager.clone()
    }

    fn provisioning_secrets(&self) -> ProvisioningSecretTransactionStore {
        ProvisioningSecretTransactionStore::in_state_dir(
            self.inner
                .overrides
                .path()
                .parent()
                .expect("override state directory"),
            self.recovery().clone(),
        )
    }

    fn observe(state: &CoordinatorState) -> CoordinatorView {
        let (phase, token, rollback_failures) = match state {
            CoordinatorState::Idle => (RouterPhase::Idle, None, Vec::new()),
            CoordinatorState::Pending(pending) => (
                if pending.confirmation_deadline.is_some() {
                    RouterPhase::Pending
                } else {
                    // An apply without a confirmed outcome remains rollback-only.
                    RouterPhase::RollbackRequired
                },
                Some(pending.token.clone()),
                Vec::new(),
            ),
            CoordinatorState::RollbackFailed(failure) => (
                RouterPhase::RollbackRequired,
                Some(failure.token.clone()),
                failure.failures.clone(),
            ),
        };
        CoordinatorView {
            confirmation_deadline: match state {
                CoordinatorState::Pending(pending) => pending.confirmation_deadline,
                _ => None,
            },
            phase,
            commit_uncertainty: None,
            cleanup_pending: false,
            token,
            rollback_failures,
            degraded: None,
        }
    }

    fn transition(&self, state: &mut CoordinatorState, next: CoordinatorState) {
        let observation = Self::observe(&next);
        *state = next;
        *self
            .inner
            .observation
            .write()
            .expect("router observation lock") = observation;
    }

    /// Read the latest published transition without waiting for runtime work.
    /// Recovery guards and housekeeping can change independently of that state.
    pub async fn view(&self) -> CoordinatorView {
        let mut view = self
            .inner
            .observation
            .read()
            .expect("router observation lock")
            .clone();
        view.commit_uncertainty = self.recovery().commit_uncertainty(
            self.inner
                .overrides
                .path()
                .parent()
                .expect("state directory"),
        );
        view.cleanup_pending = self.recovery().cleanup_pending(&self.inner.journal);
        view.degraded = self.degraded();
        if view.token.is_some() {
            if self.recovery().stopped(&self.inner.journal) {
                view.phase = RouterPhase::RecoveryRequired;
            } else if self.recovery().progress(&self.inner.journal).is_some() {
                view.phase = RouterPhase::RollbackRequired;
            }
        }
        view
    }

    /// Return the published pending/recovery token without waiting for runtime work.
    pub async fn pending_token(&self) -> Option<String> {
        self.view().await.token
    }

    /// Report whether the coordinator is idle, awaiting confirmation, or awaiting rollback recovery.
    pub async fn status(&self) -> CoordinatorStatus {
        self.view().await.status()
    }

    /// Wait until a pending/recovery transaction has returned to idle.
    ///
    /// The epoch watch closes the race between checking `status()` and
    /// registering the wakeup: an idle transition that happens in between is
    /// retained as a changed watch value.
    pub async fn wait_until_idle(&self) {
        let mut idle = self.inner.idle_epoch.subscribe();
        let mut housekeeping = self.recovery().subscribe();
        loop {
            // This is an explicit completion wait, unlike status observation.
            // Join registration/cleanup work even if its last published state
            // is idle, and only then decide whether the coordinator settled.
            let state = self.inner.state.lock().await;
            let settled = matches!(*state, CoordinatorState::Idle)
                && self.status().await == CoordinatorStatus::Idle;
            drop(state);
            if settled {
                return;
            }
            tokio::select! {
                changed = idle.changed() => if changed.is_err() { return; },
                // Housekeeping can retire metadata without changing transaction state.
                _ = housekeeping.changed() => {},
            }
        }
    }

    fn notify_idle(&self) {
        self.inner
            .idle_epoch
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }

    /// Return details retained after an incomplete rollback, if any.
    pub async fn rollback_failure(&self) -> Option<RollbackFailure> {
        match &*self.inner.state.lock().await {
            CoordinatorState::RollbackFailed(failure) => Some(failure.clone()),
            _ => None,
        }
    }

    async fn retain_committed_router_interfaces(&self) -> Result<()> {
        let committed = self
            .inner
            .overrides
            .build_candidate(&crate::core::router_candidate::RouterIntentProposal::new())
            .await?;
        let owned = committed
            .desired()
            .interfaces
            .iter()
            .map(|entry| entry.name.clone())
            .collect::<Vec<_>>();
        let owned = self.with_degraded_scope(owned);
        self.inner.manager.retain_router_interfaces(&owned).await;
        Ok(())
    }

    async fn retain_committed_router_interfaces_for_recovery(&self) -> Result<()> {
        let committed = self
            .inner
            .overrides
            .build_recovery_candidate(&crate::core::router_candidate::RouterIntentProposal::new())
            .await?;
        let owned = committed
            .desired()
            .interfaces
            .iter()
            .map(|entry| entry.name.clone())
            .collect::<Vec<_>>();
        let owned = self.with_degraded_scope(owned);
        self.inner.manager.retain_router_interfaces(&owned).await;
        Ok(())
    }

    async fn write_journal(
        &self,
        base_revision: u64,
        token: &str,
        snapshot: &RouterSnapshot,
        current_desired: &RouterDesired,
    ) -> Result<()> {
        self.recovery().before_write(&self.inner.journal).await?;
        anyhow::ensure!(
            !crate::atomic_file::regular_file_exists(&self.inner.journal)?,
            "invariant=retain_recovery_proof; journal={}; operation=write_journal; metadata_safe_to_remove=false: unresolved journal",
            self.inner.journal.display()
        );
        let journal = TransactionJournal {
            version: 4,
            base_revision,
            token: token.to_owned(),
            snapshot: snapshot.clone(),
            current_desired: current_desired.clone(),
        };
        let bytes = serde_json::to_vec(&journal)?;
        if let Some(parent) = self.inner.journal.parent() {
            let parent = parent.to_path_buf();
            tokio::task::spawn_blocking(move || {
                crate::atomic_file::ensure_private_dir(
                    &parent,
                    crate::atomic_file::PRIVATE_DIR_MODE,
                )
            })
            .await??;
        }
        crate::atomic_file::replace_preserving_on_error_async(&self.inner.journal, &bytes, 0o600)
            .await?;
        Ok(())
    }

    async fn clear_journal(&self) -> Result<()> {
        self.recovery().retire(&self.inner.journal).await?;
        Ok(())
    }

    fn next_token(&self) -> String {
        let counter = self.inner.token_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        format!("{}-{counter}-{nanos}", std::process::id())
    }
}

#[cfg(test)]
mod tests;
