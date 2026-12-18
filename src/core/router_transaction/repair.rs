//! Reapply committed intent without a confirmation window.
use super::*;

impl RouterTransactionCoordinator {
    /// Reapply committed router intent without creating a new confirmation transaction.
    pub(crate) async fn repair(&self, desired: RouterDesired) -> Result<()> {
        self.repair_inner(desired, false).await
    }

    /// Full repair at daemon start. A missing link or gateway cannot be supplied
    /// by a rewrite, so leave it to convergence without opening a transaction.
    pub(crate) async fn repair_at_startup(&self, desired: RouterDesired) -> Result<()> {
        self.inner.manager.check_dataplane_repair(&desired).await?;
        self.repair(desired).await
    }

    /// Repair committed routing and firewall state without a full subsystem reconfiguration.
    pub(crate) async fn reconcile_dataplane(&self, desired: RouterDesired) -> Result<()> {
        if self.degraded().is_some() {
            return self.repair_degraded(desired).await;
        }
        self.repair_inner(desired, true).await
    }

    /// Cleanup follows durable commit and is idempotent. Interruption needs no
    /// rollback journal: restart repeats deletions from the latest committed
    /// intent and ownership proofs, never restoring deleted permissions.
    pub(crate) async fn cleanup_removed_dataplane(&self, desired: &RouterDesired) -> Result<()> {
        // Detached caller cancellation must not release coordination while an
        // nft spawn_blocking write is still running. This task retains state
        // ownership until all removal operations settle.
        let coordinator = self.clone();
        let desired = desired.clone();
        tokio::spawn(async move { coordinator.cleanup_removed_dataplane_inner(&desired).await })
            .await
            .context("router cleanup worker failed")?
    }

    pub(super) async fn cleanup_removed_dataplane_inner(
        &self,
        desired: &RouterDesired,
    ) -> Result<()> {
        self.recovery().check_scope(self.state_root(), None)?;
        let state = self.inner.state.lock().await;
        match &*state {
            CoordinatorState::Idle => {}
            CoordinatorState::Pending(_) => {
                return Err(CoordinatorConflict::TransactionPending.into())
            }
            CoordinatorState::RollbackFailed(_) => {
                return Err(CoordinatorConflict::RollbackRecoveryRequired.into())
            }
        }
        let committed = self
            .inner
            .overrides
            .build_candidate(&crate::core::router_candidate::RouterIntentProposal::new())
            .await?;
        anyhow::ensure!(
            committed.desired() == desired,
            "router cleanup no longer matches committed intent"
        );
        self.inner.manager.cleanup_removed_dataplane(desired).await
    }

    pub(super) async fn repair_inner(
        &self,
        desired: RouterDesired,
        dataplane_only: bool,
    ) -> Result<()> {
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
        if dataplane_only && !self.inner.manager.check_dataplane_repair(&desired).await? {
            self.inner.manager.preflight(&desired).await?;
            let committed = self
                .inner
                .overrides
                .build_candidate(&crate::core::router_candidate::RouterIntentProposal::new())
                .await?;
            anyhow::ensure!(
                committed.desired() == &desired,
                "router verification no longer matches committed intent"
            );
            self.record_applied_revision(committed.base_revision());
            return Ok(());
        }
        self.inner.manager.preflight(&desired).await?;
        self.inner.manager.prepare_recovery(&desired).await?;
        let candidate = self
            .inner
            .overrides
            .build_candidate(&crate::core::router_candidate::RouterIntentProposal::new())
            .await?;
        let verified_revision =
            (candidate.desired() == &desired).then_some(candidate.base_revision());
        let snapshot = self.inner.manager.snapshot_for(&desired).await?;
        let token = self.next_token();
        let ApplyRegistration {
            preparation,
            mut state,
        } = self
            .register_apply(
                state,
                CoordinatorState::RollbackFailed(RollbackFailure {
                    token: token.clone(),
                    candidate: candidate.clone(),
                    snapshot: snapshot.clone(),
                    failures: vec!["router repair was interrupted".into()],
                    recovery_desired: Some(desired.clone()),
                }),
            )
            .await?;
        let result = match preparation {
            Ok(guard) => {
                let work = async {
                    if dataplane_only {
                        self.inner.manager.reconcile_dataplane(&desired).await
                    } else {
                        match self.inner.manager.plan(desired).await {
                            Ok(plan) => self.inner.manager.repair_transaction(&plan).await,
                            Err(error) => Err(error),
                        }
                    }
                };
                let result = match tokio::select! {
                    biased;
                    () = crate::core::mutation::cancellation_requested() => Ok(Err(anyhow::anyhow!("router repair cancelled by operator"))),
                    result = tokio::time::timeout(recovery_control::ATTEMPT_TIMEOUT, work) => result,
                } {
                    Ok(result) => result,
                    Err(_) => Err(recovery_control::failure(
                        recovery_control::FailureKind::Transient,
                        "router repair timed out; runtime outcome must be re-observed",
                    )),
                };
                match guard.finish().await {
                    Ok(()) => result,
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            let failures = self.rollback_snapshot(&token, &snapshot, false, None).await;
            if !failures.is_empty()
                && self
                    .settle_degraded(&token, &snapshot, candidate.desired())
                    .await
                    .is_none()
            {
                self.transition(
                    &mut state,
                    CoordinatorState::RollbackFailed(RollbackFailure {
                        recovery_desired: None,
                        token: token.clone(),
                        candidate,
                        snapshot,
                        failures,
                    }),
                );
                if !self.recovery().stopped(&self.inner.journal) {
                    self.spawn_timer(token, false);
                }
            } else {
                self.transition(&mut state, CoordinatorState::Idle);
                self.notify_idle();
            }
            return Err(error);
        }
        if let Err(error) = self.retain_committed_router_interfaces().await {
            self.transition(
                &mut state,
                CoordinatorState::RollbackFailed(RollbackFailure {
                    recovery_desired: None,
                    token,
                    candidate,
                    snapshot,
                    failures: vec![format!(
                        "failed to settle committed router ownership: {error:#}"
                    )],
                }),
            );
            return Err(error.context("router repair applied but ownership settlement failed"));
        }
        if let Err(error) = self.clear_journal().await {
            // Keep recovery ownership until the durable journal is resolved.
            self.transition(
                &mut state,
                CoordinatorState::RollbackFailed(RollbackFailure {
                    recovery_desired: None,
                    token,
                    candidate,
                    snapshot,
                    failures: vec![error.to_string()],
                }),
            );
            return Err(error);
        }
        self.transition(&mut state, CoordinatorState::Idle);
        self.notify_idle();
        if let Some(revision) = verified_revision {
            self.record_applied_revision(revision);
            if !dataplane_only {
                self.resolve_degraded(&candidate).await?;
            }
        }
        Ok(())
    }
}
