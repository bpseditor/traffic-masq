//! Plan admission, tentative apply and durable confirmation.
use super::*;

impl RouterTransactionCoordinator {
    /// Reject stale or conflicting plans, journal recovery state, and apply the candidate.
    /// Return a confirmation token; an unconfirmed change is rolled back after its deadline.
    pub(crate) async fn apply(&self, plan: TransactionPlan) -> Result<String> {
        match self.apply_inner(plan).await {
            Ok(token) => Ok(token),
            Err(error) => {
                if matches!(*self.inner.state.lock().await, CoordinatorState::Idle) {
                    // Rejection before registration has not changed runtime consumers.
                    // Once registered, rollback owns both journals and restores secrets
                    // before services, so there is no second repair at the API boundary.
                    self.restore_staged_provisioning_secrets().await.with_context(|| {
                        format!("router apply rejected: {error:#}; staged secret restoration failed")
                    })?;
                }
                Err(error)
            }
        }
    }

    pub(super) async fn apply_inner(&self, plan: TransactionPlan) -> Result<String> {
        self.recovery().check_scope(self.state_root(), None)?;
        let state = self.inner.state.clone().lock_owned().await;
        match &*state {
            CoordinatorState::Idle => {}
            CoordinatorState::Pending(_) => {
                return Err(CoordinatorConflict::TransactionPending.into())
            }
            CoordinatorState::RollbackFailed(_) => {
                return Err(CoordinatorConflict::RollbackRecoveryRequired.into())
            }
        }

        let committed_revision = self.inner.overrides.committed_revision().await;
        plan.candidate.ensure_base_revision(committed_revision)?;
        self.inner
            .manager
            .preflight(plan.candidate.desired())
            .await?;

        let current_snapshot = self
            .inner
            .manager
            .snapshot_for(plan.candidate.desired())
            .await?;
        if ObservationFingerprint::of(&current_snapshot)? != plan.fingerprint {
            return Err(StalePlanError.into());
        }

        let token = self.next_token();
        let ApplyRegistration {
            preparation,
            mut state,
        } = self
            .register_apply(
                state,
                CoordinatorState::Pending(PendingTransaction {
                    token: token.clone(),
                    confirmation_deadline: None,
                    candidate: plan.candidate.clone(),
                    snapshot: current_snapshot.clone(),
                }),
            )
            .await?;
        let applied = match preparation {
            Ok(guard) => {
                let result = match tokio::select! {
                    biased;
                    () = crate::core::mutation::cancellation_requested() => Ok(Err(anyhow::anyhow!("router apply cancelled by operator"))),
                    result = tokio::time::timeout(
                        recovery_control::ATTEMPT_TIMEOUT,
                        self.inner.manager.apply_transaction(&plan.plan),
                    ) => result,
                } {
                    Ok(result) => result,
                    Err(_) => Err(recovery_control::failure(
                        recovery_control::FailureKind::Transient,
                        "router apply timed out; runtime outcome must be re-observed",
                    )),
                };
                match guard.finish().await {
                    Ok(()) => result,
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        };
        if let Err(error) = applied {
            self.transition(
                &mut state,
                CoordinatorState::RollbackFailed(RollbackFailure {
                    token: token.clone(),
                    candidate: plan.candidate.clone(),
                    snapshot: current_snapshot.clone(),
                    failures: vec![format!("apply failed: {error:#}")],
                    recovery_desired: Some(plan.candidate.desired().clone()),
                }),
            );
            // The coordinator owns compensation: restore credentials before
            // any runtime consumer, and retain the journal until it succeeds.
            let failures = self
                .rollback_snapshot(
                    &token,
                    &current_snapshot,
                    false,
                    Some(plan.candidate.desired()),
                )
                .await;
            if !failures.is_empty() {
                let recovery = failures.join("; ");
                let ended = self
                    .settle_degraded(&token, &current_snapshot, plan.candidate.desired())
                    .await
                    .is_some();
                let apply_error = RouterApplyError {
                    original: error
                        .downcast_ref::<RouterApplyError>()
                        .map(|apply| apply.original.clone())
                        .unwrap_or_else(|| format!("{error:#}")),
                    rollback_failures: failures.clone(),
                };
                if ended {
                    self.transition(&mut state, CoordinatorState::Idle);
                    self.notify_idle();
                    return Err(anyhow::Error::new(apply_error).context(format!(
                        "router change failed and rollback is incomplete; saved configuration will be repaired: {recovery}"
                    )));
                }
                self.transition(
                    &mut state,
                    CoordinatorState::RollbackFailed(RollbackFailure {
                        recovery_desired: Some(plan.candidate.desired().clone()),
                        token: token.clone(),
                        candidate: plan.candidate,
                        snapshot: current_snapshot,
                        failures,
                    }),
                );
                self.spawn_timer(token.clone(), false);
                return Err(anyhow::Error::new(apply_error).context(format!(
                    "router rollback recovery remains required: {recovery}"
                )));
            }
            self.transition(&mut state, CoordinatorState::Idle);
            self.notify_idle();
            return Err(error);
        }

        self.transition(
            &mut state,
            CoordinatorState::Pending(PendingTransaction {
                token: token.clone(),
                confirmation_deadline: Some(
                    tokio::time::Instant::now() + self.inner.rollback_timeout,
                ),
                candidate: plan.candidate,
                snapshot: current_snapshot,
            }),
        );
        drop(state);
        self.spawn_rollback_timer(token.clone());
        Ok(token)
    }

    /// Keep journal publication, volatile ownership and secret binding under one
    /// owner even if the caller is cancelled during blocking persistence.
    pub(super) async fn register_apply(
        &self,
        mut state: OwnedMutexGuard<CoordinatorState>,
        next: CoordinatorState,
    ) -> Result<ApplyRegistration> {
        let coordinator = self.clone();
        tokio::spawn(async move {
            let (token, candidate, snapshot, desired, bind_secrets) = match &next {
                CoordinatorState::Pending(pending) => (
                    &pending.token,
                    &pending.candidate,
                    &pending.snapshot,
                    pending.candidate.desired(),
                    true,
                ),
                CoordinatorState::RollbackFailed(failure) => (
                    &failure.token,
                    &failure.candidate,
                    &failure.snapshot,
                    failure
                        .recovery_desired
                        .as_ref()
                        .unwrap_or(failure.candidate.desired()),
                    false,
                ),
                CoordinatorState::Idle => unreachable!("apply registration requires a snapshot"),
            };
            coordinator
                .write_journal(candidate.base_revision(), token, snapshot, desired)
                .await?;
            let token = token.clone();
            coordinator.transition(&mut state, next);
            let preparation = async {
                let guard = coordinator
                    .recovery()
                    .begin_apply(&coordinator.inner.journal)
                    .await?;
                if bind_secrets {
                    if let Err(error) = coordinator.provisioning_secrets().bind_token(&token).await
                    {
                        guard
                            .finish()
                            .await
                            .context("failed to settle secret binding outcome")?;
                        return Err(error
                            .context("failed to bind provisioning secrets to router transaction"));
                    }
                }
                Ok(guard)
            }
            .await;
            Ok(ApplyRegistration { preparation, state })
        })
        .await?
    }

    /// Discard staged credentials only before a router transaction owns them.
    pub(crate) async fn restore_staged_provisioning_secrets(&self) -> Result<()> {
        let state = self.inner.state.lock().await;
        anyhow::ensure!(
            matches!(*state, CoordinatorState::Idle),
            "router transaction owns provisioning secrets"
        );
        self.recovery().check_commit(self.state_root())?;
        let secrets = self.provisioning_secrets();
        if secrets.restore(None).await? {
            secrets.finish(None).await?;
        }
        Ok(())
    }

    /// Persist the matching pending candidate and return its new committed revision.
    /// Persistence failure keeps the transaction pending; successful commit retires recovery state.
    pub(crate) async fn commit(&self, token: &str) -> Result<u64> {
        let mut state = self.inner.state.lock().await;
        self.recovery().check_commit(self.state_root())?;
        if self.recovery().progress(&self.inner.journal).is_some() {
            return Err(CoordinatorConflict::RollbackRecoveryRequired.into());
        }
        let pending = match &*state {
            CoordinatorState::Pending(pending) => pending.clone(),
            CoordinatorState::Idle => return Err(NoPendingTransactionError.into()),
            CoordinatorState::RollbackFailed(_) => {
                return Err(CoordinatorConflict::RollbackRecoveryRequired.into())
            }
        };

        anyhow::ensure!(
            pending.token == token,
            "router transaction token does not match pending transaction"
        );
        anyhow::ensure!(
            pending
                .confirmation_deadline
                .is_some_and(|deadline| tokio::time::Instant::now() < deadline),
            "router transaction confirmation deadline expired"
        );
        let revision = self
            .inner
            .overrides
            .commit_candidate_with_token(&pending.candidate, Some(&pending.token))
            .await?;

        self.record_applied_revision(revision);

        // Ownership now matches the intent that is in force. Interfaces this
        // intent dropped were torn down as part of the apply, so holding onto
        // them would only make the set grow with every provisioning that ever
        // happened. Narrowing after the commit succeeds, never before.
        let owned: Vec<String> = pending
            .candidate
            .desired()
            .interfaces
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        let owned = self.with_degraded_scope(owned);
        self.inner.manager.retain_router_interfaces(&owned).await;
        self.expedite_degraded_repair();

        // Commit proof owns the new credentials. Cleanup is housekeeping and
        // cannot turn a durably committed transaction into a failed commit.
        if let Err(error) = self.provisioning_secrets().finish(Some(token)).await {
            tracing::warn!(%error, %token, "failed to clean committed provisioning secret journal");
        }
        self.transition(&mut state, CoordinatorState::Idle);
        self.notify_idle();
        // The persisted revision is authoritative if removal fails or the
        // process dies here. Recovery must never undo a committed revision.
        if let Err(error) = self.clear_journal().await {
            tracing::warn!(%error, "failed to remove committed transaction journal");
        }
        Ok(revision)
    }
}
