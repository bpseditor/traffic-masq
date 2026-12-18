//! Resolve a journal left by a previous process.
use super::*;

impl RouterTransactionCoordinator {
    /// Restore an interrupted transaction before accepting control requests.
    pub(crate) async fn recover(&self) -> Result<bool> {
        self.recovery().check_commit(self.state_root())?;
        let mut state = self.inner.state.lock().await;
        let journal_access_diagnostic = || {
            crate::core::recovery::RecoveryDiagnostic::fatal(
                crate::core::recovery::StartupRecoveryCode::AccessibleRouterRecoveryJournal,
                "inspect",
                crate::core::recovery::RecoveryAction::RepairStorageAccess,
            )
            .journal(self.inner.journal.clone())
            .object("router")
            .detail("expected_type", "regular_file_when_present")
            .detail(
                "expected_mode",
                format!("{:04o}", crate::atomic_file::PRIVATE_FILE_MODE),
            )
            .detail("symlink_allowed", false)
        };
        self.load_degraded()
            .await
            .context("cannot load the degraded router record")?;
        if !crate::atomic_file::regular_file_exists(&self.inner.journal)
            .with_context(journal_access_diagnostic)?
        {
            return Ok(false);
        }
        let bytes = match tokio::fs::read(&self.inner.journal).await {
            Ok(bytes) => bytes,
            // The parent state directory is trusted, but tolerate a concurrent
            // housekeeping unlink between metadata inspection and read.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error).context(journal_access_diagnostic()),
        };
        if self
            .recovery()
            .completed(&self.inner.journal, &bytes)
            .await?
        {
            self.retain_committed_router_interfaces_for_recovery()
                .await?;
            self.clear_journal().await?;
            self.transition(&mut state, CoordinatorState::Idle);
            self.notify_idle();
            return Ok(false);
        }
        // Even an unsupported schema can be retired when its token is proven
        // committed. A parse error alone is never proof of kernel ownership.
        let committed_token = self
            .inner
            .overrides
            .snapshot()
            .await
            .committed_router_transaction;
        let header: serde_json::Value = serde_json::from_slice(&bytes).with_context(|| {
            crate::core::recovery::RecoveryDiagnostic::fatal(
                crate::core::recovery::StartupRecoveryCode::DecodableRecoverySnapshot,
                "decode",
                crate::core::recovery::RecoveryAction::RestoreCoherentBackup,
            )
            .journal(self.inner.journal.clone())
            .object("router")
            .detail("required_proof", "independent_committed_transaction_token")
            .detail("backup_scope", "complete_state_directory")
        })?;
        if header
            .get("token")
            .and_then(|value| value.as_str())
            .is_some_and(|token| Some(token) == committed_token.as_deref())
        {
            let suffix = match serde_json::from_slice::<TransactionJournal>(&bytes) {
                Ok(record) if matches!(record.version, 2..=4) => "stale",
                _ => "corrupt",
            };
            if let Err(error) = self
                .recovery()
                .quarantine(&self.inner.journal, suffix)
                .await
            {
                tracing::warn!(journal = %self.inner.journal.display(), operation = "quarantine_committed_journal",
                    invariant = "committed_token_proof", metadata_safe_to_remove = true, %error,
                    "quarantine unavailable; retiring committed metadata separately");
                self.clear_journal().await?;
            }
            self.retain_committed_router_interfaces_for_recovery()
                .await?;
            self.transition(&mut state, CoordinatorState::Idle);
            self.notify_idle();
            return Ok(false);
        }
        let journal: TransactionJournal = serde_json::from_value(header).with_context(|| {
            crate::core::recovery::RecoveryDiagnostic::fatal(
                crate::core::recovery::StartupRecoveryCode::ValidRecoverySnapshot,
                "decode",
                crate::core::recovery::RecoveryAction::RestoreCoherentBackup,
            )
            .journal(self.inner.journal.clone())
            .object("router")
            .detail("required_proof", "independent_committed_transaction_token")
            .detail("backup_scope", "complete_state_directory")
        })?;
        if !matches!(journal.version, 2..=4) {
            let diagnostic = crate::core::recovery::RecoveryDiagnostic::fatal(
                crate::core::recovery::StartupRecoveryCode::SupportedSchema,
                "decode",
                crate::core::recovery::RecoveryAction::UseCompatibleDaemon,
            )
            .journal(self.inner.journal.clone())
            .object("router")
            .detail("journal_schema", journal.version)
            .detail("supported_schemas", "2,3,4")
            .detail("fallback_action", "restore_coherent_backup");
            return Err(
                anyhow::anyhow!("unsupported router transaction journal version")
                    .context(diagnostic),
            );
        }
        let revision = self.inner.overrides.committed_revision().await;
        if revision < journal.base_revision {
            let diagnostic = crate::core::recovery::RecoveryDiagnostic::fatal(
                crate::core::recovery::StartupRecoveryCode::RevisionOrder,
                "validate",
                crate::core::recovery::RecoveryAction::RestoreCoherentBackup,
            )
            .journal(self.inner.journal.clone())
            .object("router")
            .detail("journal_base_revision", journal.base_revision)
            .detail("committed_revision", revision)
            .detail("backup_scope", "complete_state_directory");
            return Err(anyhow::anyhow!(
                "transaction journal is newer than committed configuration"
            )
            .context(diagnostic));
        }
        let committed = self
            .inner
            .overrides
            .snapshot()
            .await
            .committed_router_transaction
            .as_deref()
            == Some(journal.token.as_str());
        if !committed && self.degraded_covers(&journal.token) {
            // The process ended between recording the outcome and retiring
            // this journal. Its hooks must not be replayed.
            self.retire_into_degraded(&journal.token).await?;
            self.transition(&mut state, CoordinatorState::Idle);
            self.notify_idle();
            return Ok(false);
        }
        if !committed {
            let candidate = self
                .inner
                .overrides
                .build_recovery_candidate(
                    &crate::core::router_candidate::RouterIntentProposal::new(),
                )
                .await?;
            self.transition(&mut state, CoordinatorState::RollbackFailed(RollbackFailure {
                recovery_desired: Some(journal.current_desired.clone()),
                token: journal.token.clone(), candidate, snapshot: journal.snapshot.clone(),
                failures: vec![format!("journal={}; operation=startup_rollback; invariant=restore_snapshot; metadata_safe_to_remove=false", self.inner.journal.display())],
            }));
            if let Err(error) = self
                .rollback_locked(&mut state, RollbackTrigger::Startup)
                .await
            {
                if !self.recovery().stopped(&self.inner.journal) {
                    self.spawn_timer(journal.token.clone(), false);
                }
                return Err(error);
            }
            tracing::warn!("restored interrupted router transaction");
        }
        // Rebuild volatile ownership from the durable committed intent for both
        // aborted and already-committed journals. This keeps recovery correct
        // even if the manager was constructed with a wider transient scope.
        self.retain_committed_router_interfaces_for_recovery()
            .await
            .context("failed to restore committed router ownership during recovery")?;
        self.clear_journal().await?;
        self.transition(&mut state, CoordinatorState::Idle);
        self.notify_idle();
        Ok(!committed)
    }
}
