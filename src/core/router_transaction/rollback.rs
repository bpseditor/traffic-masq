//! Compensation: manual, forced, timed and during shutdown.
use super::*;

impl RouterTransactionCoordinator {
    /// Restore the pending router snapshot, retaining failure state when restoration is incomplete.
    #[cfg(test)]
    pub(super) async fn rollback(&self) -> Result<()> {
        let mut state = self.inner.state.lock().await;
        let result = self
            .rollback_locked(&mut state, RollbackTrigger::Manual)
            .await;
        if result.is_err() && !self.recovery().stopped(&self.inner.journal) {
            if let CoordinatorState::RollbackFailed(failure) = &*state {
                self.spawn_timer(failure.token.clone(), false);
            }
        }
        result.map(|_| ())
    }

    /// Restore the pending snapshot only when its token matches the supplied token.
    pub(crate) async fn rollback_with_token(&self, token: &str) -> Result<()> {
        self.finish_recovery(token, RollbackTrigger::Manual)
            .await?
            .complete()
    }

    /// Make one final restoration attempt and end the transaction either way,
    /// unless credentials, ownership reconstruction or storage are unresolved.
    pub(crate) async fn force_cancel(&self, token: &str) -> Result<RollbackOutcome> {
        self.finish_recovery(token, RollbackTrigger::ForceCancel)
            .await
    }

    pub(super) async fn finish_recovery(
        &self,
        token: &str,
        trigger: RollbackTrigger,
    ) -> Result<RollbackOutcome> {
        let mut state = self.inner.state.lock().await;
        let expected = match &*state {
            CoordinatorState::Pending(pending) => &pending.token,
            CoordinatorState::RollbackFailed(failure) => &failure.token,
            CoordinatorState::Idle => return Err(NoPendingTransactionError.into()),
        };
        anyhow::ensure!(
            expected == token,
            "router transaction token does not match pending transaction"
        );
        if trigger == RollbackTrigger::ForceCancel {
            anyhow::ensure!(
                matches!(&*state, CoordinatorState::RollbackFailed(_)),
                "only a failed router rollback can be cancelled"
            );
        }
        let result = self.rollback_locked(&mut state, trigger).await;
        if trigger == RollbackTrigger::Manual
            && result.is_err()
            && !self.recovery().stopped(&self.inner.journal)
        {
            if let CoordinatorState::RollbackFailed(failure) = &*state {
                self.spawn_timer(failure.token.clone(), false);
            }
        }
        result
    }

    pub(super) async fn rollback_locked(
        &self,
        state: &mut CoordinatorState,
        trigger: RollbackTrigger,
    ) -> Result<RollbackOutcome> {
        self.recovery().check_commit(self.state_root())?;
        let manual = matches!(
            trigger,
            RollbackTrigger::Manual
                | RollbackTrigger::AdministrativeShutdown
                | RollbackTrigger::ForceCancel
        );
        if manual {
            self.admit_recovery(state, trigger)
                .await
                .map_err(|error| RecoveryConflict(format!("{error:#}")))?;
        }
        let recovery_desired = match &*state {
            CoordinatorState::RollbackFailed(failure) => failure.recovery_desired.clone(),
            CoordinatorState::Pending(pending)
                if pending.confirmation_deadline.is_none()
                    || self.recovery().progress(&self.inner.journal).is_some() =>
            {
                Some(pending.candidate.desired().clone())
            }
            _ => None,
        };
        let (token, candidate, snapshot) = match &*state {
            CoordinatorState::Pending(pending) => (
                pending.token.clone(),
                pending.candidate.clone(),
                pending.snapshot.clone(),
            ),
            CoordinatorState::RollbackFailed(failure) => (
                failure.token.clone(),
                failure.candidate.clone(),
                failure.snapshot.clone(),
            ),
            CoordinatorState::Idle => return Err(NoPendingTransactionError.into()),
        };

        // A request may have been cancelled after durable commit but before
        // clearing volatile pending state. Commit proof always wins over rollback.
        if self
            .inner
            .overrides
            .snapshot()
            .await
            .committed_router_transaction
            .as_deref()
            == Some(token.as_str())
        {
            self.retain_committed_router_interfaces_for_recovery()
                .await?;
            self.clear_journal().await?;
            if let Err(error) = self.provisioning_secrets().finish(Some(&token)).await {
                tracing::warn!(%error, %token, "failed to clean committed provisioning secret journal");
            }
            self.transition(state, CoordinatorState::Idle);
            self.notify_idle();
            return if matches!(
                trigger,
                RollbackTrigger::Manual | RollbackTrigger::ForceCancel
            ) {
                Err(NoPendingTransactionError.into())
            } else {
                Ok(RollbackOutcome::default())
            };
        }
        let journal_exists = match crate::atomic_file::regular_file_exists(&self.inner.journal) {
            Ok(exists) => exists,
            Err(error) => {
                if let Err(persistence) = self
                    .recovery()
                    .stop(
                        &self.inner.journal,
                        recovery_control::FailureKind::Storage,
                        format!("{error:#}"),
                    )
                    .await
                {
                    return Err(
                        persistence.context(format!("journal inspection failed: {error:#}"))
                    );
                }
                return Err(error.into());
            }
        };
        if trigger == RollbackTrigger::ForceCancel {
            anyhow::ensure!(journal_exists, "cancellation requires recovery evidence");
        }
        if manual && !journal_exists {
            self.write_journal(
                candidate.base_revision(),
                &token,
                &snapshot,
                candidate.desired(),
            )
            .await?;
        }
        let result = self
            .restore_snapshot(
                &token,
                &snapshot,
                manual,
                recovery_desired.as_ref(),
                trigger == RollbackTrigger::ForceCancel,
            )
            .await;
        match result {
            Ok(deferred) => {
                self.transition(state, CoordinatorState::Idle);
                self.notify_idle();
                if trigger == RollbackTrigger::Timeout {
                    tracing::warn!("router transaction automatically rolled back after timeout");
                }
                Ok(RollbackOutcome {
                    sharing_deferred: deferred,
                    unresolved: Vec::new(),
                })
            }
            Err(error) => {
                let attempted = recovery_desired.as_ref().unwrap_or(candidate.desired());
                if let Some(unresolved) = self.settle_degraded(&token, &snapshot, attempted).await {
                    self.transition(state, CoordinatorState::Idle);
                    self.notify_idle();
                    return Ok(RollbackOutcome {
                        sharing_deferred: false,
                        unresolved,
                    });
                }
                let message = format!("{error:#}");
                let failures = vec![message.clone()];
                self.transition(
                    state,
                    CoordinatorState::RollbackFailed(RollbackFailure {
                        recovery_desired: recovery_desired.clone(),
                        token,
                        candidate,
                        snapshot,
                        failures,
                    }),
                );
                Err(anyhow::anyhow!("router rollback failed: {message}"))
            }
        }
    }

    pub(super) async fn rollback_snapshot(
        &self,
        token: &str,
        snapshot: &RouterSnapshot,
        manual: bool,
        recovery_desired: Option<&RouterDesired>,
    ) -> Vec<String> {
        self.restore_snapshot(token, snapshot, manual, recovery_desired, false)
            .await
            .err()
            .map(|error| vec![format!("{error:#}")])
            .unwrap_or_default()
    }

    pub(super) async fn restore_snapshot(
        &self,
        token: &str,
        snapshot: &RouterSnapshot,
        manual: bool,
        recovery_desired: Option<&RouterDesired>,
        final_pass: bool,
    ) -> Result<bool> {
        let ledger = &self.inner.restoration;
        *ledger.lock().expect("restoration ledger lock") = None;
        self.recovery()
            .run_with_gateway_probe(
                &self.inner.journal,
                manual,
                final_pass,
                |probe_gateway| async move {
                    // Startup and timers never infer permission from a second journal.
                    if !manual {
                        self.recovery()
                            .check_rollback_scope(
                                self.inner.journal.parent().expect("state directory"),
                                None,
                                &self.inner.journal,
                            )
                            .map_err(|error| {
                                recovery_control::failure(
                                    recovery_control::FailureKind::Conflict,
                                    format!("{error:#}"),
                                )
                            })?;
                    }
                    if probe_gateway {
                        if let Err(error) = self.inner.manager.probe_gateway(snapshot).await {
                            // An earlier attempt of this session restored the
                            // snapshot; only derived sharing is unresolved.
                            *ledger.lock().expect("restoration ledger lock") =
                                Some(vec![format!("{error:#}")]);
                            return Err(error);
                        }
                    }
                    if let Some(desired) = recovery_desired {
                        self.inner
                            .manager
                            .prepare_recovery(desired)
                            .await
                            .context("failed to reconstruct partially-applied router state")?;
                    }
                    let secrets = self.provisioning_secrets();
                    // Do not start runtime consumers until their credentials are restored.
                    let restored = secrets
                        .restore(Some(token))
                        .await
                        .context("failed to restore provisioning secrets")?;
                    *ledger.lock().expect("restoration ledger lock") = Some(Vec::new());
                    let (errors, deferred) = self.inner.manager.restore(snapshot, final_pass).await;
                    *ledger.lock().expect("restoration ledger lock") = (!errors.is_empty())
                        .then(|| errors.iter().map(|error| format!("{error:#}")).collect());
                    RouterManager::restoration_result(errors)?;
                    if restored {
                        secrets.finish(Some(token)).await?;
                    }
                    self.retain_committed_router_interfaces_for_recovery()
                        .await?;
                    self.clear_journal().await?;
                    Ok(deferred)
                },
            )
            .await
    }

    /// Shutdown is automatic work and must never restart a stopped cycle.
    pub(crate) async fn rollback_for_shutdown(&self) -> Result<()> {
        let mut state = self.inner.state.lock().await;
        self.rollback_locked(&mut state, RollbackTrigger::Shutdown)
            .await?
            .complete()
    }

    /// Explicit stop retries pending recovery but still respects durable commit proof.
    pub(crate) async fn cancel_pending_for_shutdown(&self) -> Result<()> {
        let mut state = self.inner.state.lock().await;
        self.rollback_locked(&mut state, RollbackTrigger::AdministrativeShutdown)
            .await?
            .complete()
    }

    #[cfg(test)]
    pub(super) async fn rollback_timeout_fired(&self, token: &str) -> bool {
        self.rollback_timeout_fired_for_epoch(token, None).await
    }

    pub(super) async fn rollback_timeout_fired_for_epoch(
        &self,
        token: &str,
        epoch: Option<u64>,
    ) -> bool {
        let gate = self
            .inner
            .timeout_mutation_gate
            .read()
            .expect("router timeout mutation-gate lock poisoned")
            .clone();
        let _network_mutation = match &gate {
            Some(gate) => Some(gate.execute().await),
            None => None,
        };
        let mut state = self.inner.state.lock().await;
        if epoch.is_some_and(|epoch| self.inner.timer_epoch.load(Ordering::SeqCst) != epoch) {
            return false;
        }
        if self.recovery().check_commit(self.state_root()).is_err() {
            return false;
        }
        match &*state {
            CoordinatorState::Pending(pending) if pending.token == token => {}
            CoordinatorState::RollbackFailed(failure) if failure.token == token => {}
            _ => return false,
        }
        if let Err(error) = self
            .rollback_locked(&mut state, RollbackTrigger::Timeout)
            .await
        {
            tracing::error!(%error, "automatic router rollback failed; will retry");
            return !self.recovery().stopped(&self.inner.journal);
        }
        false
    }

    pub(super) fn spawn_rollback_timer(&self, token: String) {
        self.spawn_timer(token, true);
    }

    pub(super) fn spawn_timer(&self, token: String, confirmation: bool) {
        let coordinator = self.clone();
        let epoch = self.inner.timer_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let timeout = if confirmation {
            self.inner.rollback_timeout
        } else {
            self.recovery().retry_delay(&self.inner.journal)
        };
        let deadline = tokio::time::Instant::now() + timeout;
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            while coordinator.inner.timer_epoch.load(Ordering::SeqCst) == epoch
                && coordinator
                    .rollback_timeout_fired_for_epoch(&token, Some(epoch))
                    .await
            {
                // No mutation/state locks are retained between attempts.
                tokio::time::sleep(
                    coordinator
                        .recovery()
                        .retry_delay(&coordinator.inner.journal),
                )
                .await;
            }
        });
    }
}
