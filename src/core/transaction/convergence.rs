//! Hand an incomplete interface rollback over to ordinary convergence.
use super::journal::InterfaceJournalStore;
use super::*;

impl NetworkTransactionManager {
    /// End a stopped transaction whose credentials were restored. The published
    /// restoration stays desired, so the converger keeps working on it. Returns
    /// false when the stop must be preserved. The caller holds the transaction.
    pub(super) async fn end_unfinished(
        &self,
        token: &str,
        snapshot: &InterfaceSnapshot,
        cause: &str,
    ) -> bool {
        let desired = self.desired();
        // Without a converger nobody would finish the restoration.
        if !matches!(desired.converger_state(), ConvergerState::Running) {
            return false;
        }
        let path = self.journal_path(&snapshot.name);
        if !can_hand_over(self.recovery(), &path) {
            return false;
        }
        let _lane = desired.runtime_locks.lock(&snapshot.name).await;
        if let Err(error) = self
            .journal_store()
            .hand_over(token, snapshot, cause.to_owned())
            .await
        {
            tracing::error!(%token, error = %format!("{error:#}"),
                "cannot hand interface restoration over; explicit retry required");
            return false;
        }
        self.inner.pending.lock().await.remove(token);
        self.inner
            .timer_epochs
            .lock()
            .expect("interface timer epoch lock")
            .remove(token);
        true
    }
}

/// Only an exhausted or definite runtime failure may end a transaction.
/// Suspect storage and an unknown commit keep their fence.
pub(super) fn can_hand_over(
    recovery: &crate::core::recovery::RecoveryState,
    journal: &std::path::Path,
) -> bool {
    recovery.stopped(journal)
        && recovery.progress(journal).is_some_and(|progress| {
            !matches!(
                progress.failure_kind,
                recovery_control::FailureKind::Storage
                    | recovery_control::FailureKind::CommitIndeterminate
            )
        })
}

/// Publish restorations inherited from startup recovery. Live ones already are.
pub(crate) async fn publish_interface_restorations(desired: &DesiredNetworkState) -> Result<()> {
    let root = desired.state_dir();
    for restoration in desired.recovery().interface_restorations(root) {
        let name = &restoration.snapshot.name;
        let _lane = desired.runtime_locks.lock(name).await;
        // A newer change may have taken over while this waited for the lane.
        let current = desired.recovery().interface_restoration(root, name);
        if current.is_none_or(|current| current.token != restoration.token)
            || desired.operation_for(name).await.is_some()
        {
            continue;
        }
        let committed = desired.committed_interface(name).await?;
        desired
            .restore(&restoration.token, restoration.snapshot.clone(), committed)
            .await;
    }
    Ok(())
}

/// Record what convergence achieved for an unfinished restoration. The caller
/// holds the interface lane and passes the restoration it worked on.
pub(crate) async fn settle_interface_restoration(
    desired: &DesiredNetworkState,
    token: &str,
    name: &str,
    outcome: &Result<()>,
) {
    let root = desired.state_dir();
    if let Err(error) = outcome {
        desired
            .recovery()
            .interface_restoration_failed(root, name, format!("{error:#}"));
        return;
    }
    let store = InterfaceJournalStore::new(root, desired.recovery().clone());
    if let Err(error) = store.retire(name).await {
        desired
            .recovery()
            .interface_restoration_failed(root, name, format!("{error:#}"));
        return;
    }
    desired.recovery().end_interface_restoration(root, name);
    desired.withdraw(token).await;
    tracing::info!(interface = %name, %token, "unfinished interface rollback completed by convergence");
}
