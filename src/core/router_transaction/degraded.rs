//! Outcome of a router rollback that could not restore every resource.
//!
//! The transaction ends and its journal is retired, so the router no longer
//! fences unrelated work. This record keeps what the journal proved: which
//! interfaces and VPN hops may still carry leftovers. It is removed only after
//! committed intent has been applied and verified and those leftovers are gone.
use std::collections::BTreeSet;

use super::*;
use crate::core::interface::InterfaceSnapshot;
use crate::core::vpn_chain::VpnHopDesired;

const VERSION: u32 = 1;
const RETRY_BASE: Duration = Duration::from_secs(30);
const RETRY_MAX: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DegradedRecord {
    version: u32,
    /// Latest transaction whose journal this record supersedes.
    token: String,
    /// Interfaces the router must keep in scope until they are verified.
    owned: BTreeSet<String>,
    /// Oldest known state of each interface. A later failure must not replace
    /// it with a snapshot of an already degraded one.
    interfaces: Vec<InterfaceSnapshot>,
    vpn_hops: Vec<VpnHopDesired>,
    unresolved: Vec<String>,
}

pub(super) struct Degraded {
    record: DegradedRecord,
    next_attempt: tokio::time::Instant,
    delay: Duration,
}

/// The transaction has ended, but not every resource was restored.
#[derive(Debug, Error)]
#[error("rollback incomplete; saved configuration is in force and will be repaired: {}", .0.join("; "))]
pub(crate) struct RollbackDegraded(pub(crate) Vec<String>);

/// Automatic repair of a degraded router is paced by its own budget.
#[derive(Debug, Error)]
#[error("router is degraded; next automatic repair in {0} s: {1}")]
struct RepairDeferred(u64, String);

impl DegradedRecord {
    fn merge(
        &mut self,
        token: &str,
        snapshot: &RouterSnapshot,
        attempted: &RouterDesired,
        unresolved: Vec<String>,
    ) {
        self.version = VERSION;
        self.token = token.to_owned();
        self.owned
            .extend(attempted.interfaces.iter().map(|entry| entry.name.clone()));
        for interface in &snapshot.interfaces {
            self.owned.insert(interface.name.clone());
            if !self
                .interfaces
                .iter()
                .any(|known| known.name == interface.name)
            {
                self.interfaces.push(interface.clone());
            }
        }
        for hop in snapshot
            .vpn_chain
            .previous_hops
            .iter()
            .chain(&attempted.vpn_chain)
        {
            if !self.vpn_hops.contains(hop) {
                self.vpn_hops.push(hop.clone());
            }
        }
        self.unresolved = unresolved;
    }
}

impl RouterTransactionCoordinator {
    fn degraded_path(&self) -> std::path::PathBuf {
        self.inner.journal.with_file_name("router-degraded.json")
    }

    fn state_root(&self) -> &std::path::Path {
        self.inner.journal.parent().expect("state directory")
    }

    fn set_degraded(&self, next: Option<Degraded>) {
        self.recovery()
            .set_router_degraded(self.state_root(), next.is_some());
        *self.inner.degraded.lock().expect("degraded router lock") = next;
    }

    fn degraded_record(&self) -> Option<DegradedRecord> {
        self.inner
            .degraded
            .lock()
            .expect("degraded router lock")
            .as_ref()
            .map(|state| state.record.clone())
    }

    /// Resources left unresolved by an ended transaction, if any.
    pub fn degraded(&self) -> Option<Vec<String>> {
        self.degraded_record().map(|record| record.unresolved)
    }

    pub(super) fn degraded_covers(&self, token: &str) -> bool {
        self.degraded_record()
            .is_some_and(|record| record.token == token)
    }

    /// Add interfaces that may still carry leftovers to a committed scope.
    pub(super) fn with_degraded_scope(&self, mut interfaces: Vec<String>) -> Vec<String> {
        if let Some(record) = self.degraded_record() {
            interfaces.extend(record.owned);
            interfaces.sort();
            interfaces.dedup();
        }
        interfaces
    }

    async fn save_degraded(&self, record: &DegradedRecord) -> Result<()> {
        let bytes = serde_json::to_vec(record)?;
        crate::atomic_file::replace_preserving_on_error_async(
            &self.degraded_path(),
            &bytes,
            crate::atomic_file::PRIVATE_FILE_MODE,
        )
        .await?;
        Ok(())
    }

    /// End a stopped transaction whose credentials were restored and whose
    /// restoration hooks ran. Returns `None` when the stop must be preserved:
    /// automatic attempts remain, prerequisites failed, or storage is suspect.
    pub(super) async fn settle_degraded(
        &self,
        token: &str,
        snapshot: &RouterSnapshot,
        attempted: &RouterDesired,
    ) -> Option<Vec<String>> {
        let journal = &self.inner.journal;
        if !self.recovery().stopped(journal) {
            return None;
        }
        let progress = self.recovery().progress(journal)?;
        if matches!(
            progress.failure_kind,
            recovery_control::FailureKind::Storage
                | recovery_control::FailureKind::CommitIndeterminate
        ) {
            return None;
        }
        let mut unresolved = self
            .inner
            .restoration
            .lock()
            .expect("restoration ledger lock")
            .take()?;
        if unresolved.is_empty() {
            // A timeout hides which hooks finished. Treat all as unverified.
            unresolved.push(format!("all router resources: {}", progress.last_error));
        }
        let mut record = self.degraded_record().unwrap_or_default();
        record.merge(token, snapshot, attempted, unresolved.clone());
        // Publish before retiring the journal: a crash in between leaves both,
        // and startup finishes the hand-over by matching the token.
        if let Err(error) = self.save_degraded(&record).await {
            tracing::error!(error = %format!("{error:#}"),
                "cannot record degraded router state; keeping the transaction journal");
            return None;
        }
        let delay = self
            .inner
            .degraded
            .lock()
            .expect("degraded router lock")
            .as_ref()
            .map_or(RETRY_BASE, |state| state.delay);
        self.set_degraded(Some(Degraded {
            record,
            next_attempt: tokio::time::Instant::now() + delay,
            delay,
        }));
        if let Err(error) = self.retire_into_degraded(token).await {
            tracing::error!(error = %format!("{error:#}"),
                "cannot retire router transaction; explicit retry required");
            return None;
        }
        tracing::error!(%token, unresolved = %unresolved.join("; "),
            "router rollback incomplete; transaction ended in degraded state");
        Some(unresolved)
    }

    /// Repeatable hand-over after the degraded record is durable.
    pub(super) async fn retire_into_degraded(&self, token: &str) -> Result<()> {
        let secrets = self.provisioning_secrets();
        if secrets.restore(Some(token)).await? {
            secrets.finish(Some(token)).await?;
        }
        self.retain_committed_router_interfaces_for_recovery()
            .await?;
        self.clear_journal().await
    }

    /// Reload evidence and reconstruct ownership before any router write.
    pub(super) async fn load_degraded(&self) -> Result<()> {
        let path = self.degraded_path();
        if !crate::atomic_file::regular_file_exists(&path)? {
            return Ok(());
        }
        let bytes = tokio::fs::read(&path).await?;
        let record = match serde_json::from_slice::<DegradedRecord>(&bytes) {
            Ok(record) if record.version == VERSION => record,
            outcome => {
                let cause = match outcome {
                    Ok(record) => format!("unsupported version {}", record.version),
                    Err(error) => error.to_string(),
                };
                // Committed intent and the address journal stay authoritative.
                // Keep the unreadable evidence under another name for inspection.
                self.recovery().quarantine(&path, "corrupt").await?;
                tracing::error!(path = %path.display(), %cause,
                    "degraded router record is unreadable and was preserved as corrupt");
                let record = DegradedRecord {
                    version: VERSION,
                    unresolved: vec![format!(
                        "unreadable degraded router record preserved next to {}: {cause}",
                        path.display()
                    )],
                    ..Default::default()
                };
                self.save_degraded(&record).await?;
                record
            }
        };
        let hops = record.vpn_hops.clone();
        self.set_degraded(Some(Degraded {
            record,
            next_attempt: tokio::time::Instant::now(),
            delay: RETRY_BASE,
        }));
        let committed = self
            .inner
            .overrides
            .build_recovery_candidate(&crate::core::router_candidate::RouterIntentProposal::new())
            .await?;
        for hop in hops {
            let mut desired = committed.desired().clone();
            desired.vpn_chain = vec![hop];
            if let Err(error) = self.inner.manager.prepare_recovery(&desired).await {
                tracing::warn!(error = %format!("{error:#}"),
                    "cannot reclaim a VPN hop of the degraded router");
            }
        }
        self.retain_committed_router_interfaces_for_recovery().await
    }

    /// New intent deserves a prompt attempt; device events do not.
    pub(super) fn expedite_degraded_repair(&self) {
        if let Some(state) = self
            .inner
            .degraded
            .lock()
            .expect("degraded router lock")
            .as_mut()
        {
            state.next_attempt = tokio::time::Instant::now();
            state.delay = RETRY_BASE;
        }
    }

    /// Converge the whole router, paced so a permanent conflict cannot churn it.
    pub(super) async fn repair_degraded(&self, desired: RouterDesired) -> Result<()> {
        {
            let guard = self.inner.degraded.lock().expect("degraded router lock");
            let Some(state) = guard.as_ref() else {
                return Ok(());
            };
            let wait = state
                .next_attempt
                .saturating_duration_since(tokio::time::Instant::now());
            if !wait.is_zero() {
                return Err(RepairDeferred(
                    wait.as_secs().max(1),
                    state.record.unresolved.join("; "),
                )
                .into());
            }
        }
        // Observation only: waiting for a link or gateway spends no attempt.
        // Missing owned routes or tunnels do not wait, because this repair is
        // what brings them back.
        self.inner.manager.check_dataplane_repair(&desired).await?;
        let result = self.repair_inner(desired, false).await;
        if result.is_err() {
            if let Some(state) = self
                .inner
                .degraded
                .lock()
                .expect("degraded router lock")
                .as_mut()
            {
                state.delay = (state.delay * 2).min(RETRY_MAX);
                state.next_attempt = tokio::time::Instant::now() + state.delay;
            }
        }
        result
    }

    /// Committed intent is applied and verified. Clean interfaces it does not
    /// mention, then drop the evidence. The caller holds coordinator state.
    pub(super) async fn resolve_degraded(&self, committed: &RouterCandidate) -> Result<()> {
        let Some(mut record) = self.degraded_record() else {
            return Ok(());
        };
        let configured = &committed.effective_config().network.interfaces;
        let mut errors = Vec::new();
        for snapshot in &record.interfaces {
            // Configured interfaces follow saved intent, which may be newer.
            if configured.contains_key(&snapshot.name) {
                continue;
            }
            if let Err(error) = self.inner.manager.restore_interface(snapshot).await {
                if recovery_control::classify(&error)
                    == recovery_control::FailureKind::DeviceMissing
                {
                    tracing::warn!(interface = %snapshot.name, "leftover interface is absent");
                    continue;
                }
                errors.push(format!("{}: {error:#}", snapshot.name));
            }
        }
        if !errors.is_empty() {
            record.unresolved = errors.clone();
            self.save_degraded(&record).await?;
            if let Some(state) = self
                .inner
                .degraded
                .lock()
                .expect("degraded router lock")
                .as_mut()
            {
                state.record = record;
            }
            return Err(RollbackDegraded(errors).into());
        }
        crate::atomic_file::remove_preserving_on_error_async(
            &self.degraded_path(),
            crate::atomic_file::PRIVATE_FILE_MODE,
        )
        .await?;
        self.set_degraded(None);
        self.retain_committed_router_interfaces().await?;
        tracing::info!("degraded router repaired; saved configuration verified");
        Ok(())
    }
}
