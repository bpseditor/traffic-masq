//! A stopped router pauses interface convergence. Restore the router first
//! only when its entire rollback is independent of every stopped interface.
use super::*;
use crate::core::route::RouteSnapshot;
use crate::core::router::VpnChainSnapshot;
use crate::firewall::{RouterDataplaneDesired, RouterDataplaneTarget};
use std::collections::BTreeSet;

#[derive(Default)]
struct RecoveryScope {
    interfaces: BTreeSet<String>,
}

impl RecoveryScope {
    fn forwarding(&mut self, rules: &RouterDataplaneDesired) -> Result<()> {
        rules.validate()?;
        for rule in rules.forwarding.iter().flatten() {
            self.interfaces.extend([rule.from.clone(), rule.to.clone()]);
        }
        for rule in &rules.port_forwards {
            self.interfaces.extend([rule.from.clone(), rule.to.clone()]);
        }
        Ok(())
    }

    fn intent(&mut self, desired: &RouterDesired) -> Result<()> {
        anyhow::ensure!(
            desired.standalone_vpn.is_none()
                && desired.vpn_chain.is_empty()
                && desired.routes.is_empty()
                && desired.uplink_wifi.is_none()
                && desired.output_wifi.is_empty()
                && desired.uplink_dhcp.is_none(),
            "cannot isolate shared VPN, routing, radio or DHCP client recovery"
        );
        for entry in &desired.interfaces {
            anyhow::ensure!(
                !entry.config.wifi_concurrent
                    && entry.config.wifi.is_none()
                    && entry.config.wifi_client.is_none()
                    && entry.config.dhcp_client.is_none(),
                "shared radio or DHCP client dependency on {}",
                entry.name
            );
            self.interfaces.insert(entry.name.clone());
        }
        self.interfaces
            .extend(desired.dhcp.iter().map(|s| s.interface.clone()));
        if let RouterDataplaneTarget::Enabled(rules) = &desired.dataplane {
            self.forwarding(rules)?;
        }
        Ok(())
    }

    fn snapshot(&mut self, saved: &RouterSnapshot) -> Result<()> {
        anyhow::ensure!(
            saved.routes == RouteSnapshot::empty()
                && saved.vpn_chain == VpnChainSnapshot::empty()
                && saved.dataplane.owned_firewall_integrity
                    == crate::firewall::OwnedFirewallIntegrity::Intact,
            "shared routing, VPN or firewall recovery requires exclusive access"
        );
        self.interfaces
            .extend(saved.dataplane.sharing.recovery_interfaces()?);
        if let Some(rules) = &saved.dataplane.owned {
            self.forwarding(rules)?;
        }
        self.interfaces
            .extend(saved.interfaces.iter().map(|s| s.name.clone()));
        self.interfaces
            .extend(saved.dhcp.iter().map(|s| s.interface.clone()));
        self.interfaces
            .extend(saved.dhcp_absent_interfaces.iter().cloned());
        for (name, active) in saved
            .uplink_wifi
            .iter()
            .map(|s| (&s.interface, s.spec.is_some()))
            .chain(
                saved
                    .output_wifi
                    .iter()
                    .map(|s| (&s.interface, s.spec.is_some())),
            )
            .chain(
                saved
                    .dhcp_clients
                    .iter()
                    .map(|s| (&s.interface, s.spec.is_some())),
            )
        {
            anyhow::ensure!(!active, "shared radio or DHCP client snapshot on {name}");
            self.interfaces.insert(name.clone());
        }
        Ok(())
    }
}

impl RouterTransactionCoordinator {
    pub(super) async fn admit_recovery(
        &self,
        state: &CoordinatorState,
        trigger: RollbackTrigger,
    ) -> Result<()> {
        let journal = &self.inner.journal;
        let root = journal.parent().expect("state directory");
        let recovery = self.recovery();
        let ordinary = recovery.check_rollback_scope(root, None, journal);
        let CoordinatorState::RollbackFailed(failed) = state else {
            return ordinary;
        };
        if ordinary.is_ok()
            || !recovery.stopped(journal)
            || trigger == RollbackTrigger::AdministrativeShutdown
        {
            return ordinary;
        }
        recovery.check_commit(root)?;
        let directory = root.join("interface-transactions");
        let stops: Vec<_> = recovery
            .stopped_journals(root)
            .into_iter()
            .filter(|path| path.parent() == Some(directory.as_path()))
            .collect();
        if stops.is_empty() {
            return ordinary;
        }
        // Reject unrelated global stops, cleanup and foreign ownership before observations.
        recovery.check_router_retry(root, &stops)?;
        anyhow::ensure!(
            !self.provisioning_secrets().journal_present()?,
            "pending provisioning credentials require exclusive recovery"
        );
        anyhow::ensure!(
            crate::atomic_file::regular_file_exists(journal)?,
            "missing router snapshot"
        );
        let bytes = zeroize::Zeroizing::new(tokio::fs::read(journal).await?);
        recovery.verify_stopped_snapshot(journal, &bytes).await?;
        let record: TransactionJournal = serde_json::from_slice(&bytes)?;
        anyhow::ensure!(
            record.version == 4
                && record.token == failed.token
                && record.snapshot == failed.snapshot
                && record.base_revision == self.inner.overrides.committed_revision().await,
            "router recovery needs a current, matching snapshot"
        );
        let committed = self
            .inner
            .overrides
            .build_recovery_candidate(&crate::core::router_candidate::RouterIntentProposal::new())
            .await?;
        let mut scope = RecoveryScope::default();
        scope.intent(&record.current_desired)?;
        scope.intent(failed.candidate.desired())?;
        scope.intent(committed.desired())?;
        scope.snapshot(&record.snapshot)?;
        scope
            .interfaces
            .extend(self.inner.manager.recovery_owners().await?);
        scope.snapshot(
            &self
                .inner
                .manager
                .snapshot_for(&record.current_desired)
                .await?,
        )?;
        for path in &stops {
            let name = path
                .file_stem()
                .and_then(|v| v.to_str())
                .context("invalid interface stop")?;
            anyhow::ensure!(
                path == &directory.join(format!("{name}.json")) && !scope.interfaces.contains(name),
                "router and interface recovery both require {name}; keep both journals"
            );
            crate::core::transaction::verify_isolated_stop(recovery, root, name).await?;
        }
        recovery.check_router_retry(root, &stops)
    }
}
