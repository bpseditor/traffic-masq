//! Runtime interface convergence and network process integrity workers.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use futures_util::{stream::FuturesUnordered, FutureExt, StreamExt};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{self, MissedTickBehavior};

use crate::config::{AppConfig, InterfaceConfig, VpnPolicyMode};
use crate::core::admission::{Needs, WriteAdmission};
use crate::core::desired::DesiredNetworkState;
use crate::core::interface::InterfaceManager;
use crate::core::mutation::NetworkMutationGate;
use crate::core::override_manager::RuntimeOverrideManager;
use crate::core::ownership::AddressOwnershipJournal;
use crate::core::router::RouterDesired;
use crate::core::router_transaction::RouterTransactionCoordinator;
use crate::core::vpn_policy_manager::{vpn_policy_desired, vpn_policy_teardown_target};
use crate::dhcp::client::{DhcpClientSpec, DhcpClientSupervisor};
use crate::dhcp::supervisor::{DhcpServiceSpec, DhcpSupervisor};
use crate::firewall::missing_router_dataplane_interface;
use crate::netlink::events::KernelEvent;
use crate::netlink::{AddressOwner, Ipv4AddressInfo, NetworkInterface, NetworkProvider};
use crate::wifi::{HostapdSupervisor, WifiClientSupervisor};

mod adapters;
mod interface;
mod workers;

pub(super) use adapters::*;
pub(super) use interface::*;
pub(super) use workers::*;

use super::{shutdown_requested, ProductionVpnPolicyManager};

/// Each worker reports transitions immediately and summarizes persistent failures.
#[derive(Default)]
pub(super) struct ConvergenceLog {
    last: Option<(String, time::Instant, u64)>,
}

impl ConvergenceLog {
    fn report(&mut self, result: &Result<()>) {
        self.report_with(result, log_router_dataplane_convergence_error);
    }

    fn report_with(&mut self, result: &Result<()>, first: impl FnOnce(&anyhow::Error)) {
        let Err(error) = result else {
            if let Some((_, _, suppressed)) = self.last.take() {
                tracing::info!(suppressed, "network convergence recovered");
            }
            return;
        };
        let key = format!("{error:#}");
        let now = time::Instant::now();
        if let Some((previous, at, suppressed)) = &mut self.last {
            if *previous == key {
                *suppressed += 1;
                if now.duration_since(*at) < Duration::from_secs(300) {
                    return;
                }
                tracing::warn!(suppressed = *suppressed, error = %key,
                    "network convergence remains degraded");
                *at = now;
                *suppressed = 0;
                return;
            }
        }
        first(error);
        self.last = Some((key, now, 0));
    }
}

fn log_router_dataplane_convergence_error(error: &anyhow::Error) {
    if let Some(reason) = error.downcast_ref::<crate::firewall::sharing::SharingUnavailable>() {
        tracing::warn!(%reason, "sharing repair deferred until the link or route returns");
    } else if let Some(missing) = missing_router_dataplane_interface(error) {
        tracing::warn!(
            interface = %missing.interface,
            role = %missing.role,
            error = %format!("{error:#}"),
            hint = "Check ip link; reconnect the adapter or update the interface name in router configuration. Retrying automatically when it appears.",
            "router dataplane convergence is deferred until the interface appears; daemon remains operational"
        );
    } else {
        tracing::warn!(error = %format!("{error:#}"), "router dataplane convergence failed");
    }
}

pub(super) async fn reconcile_router_dataplane(
    router: &RouterTransactionCoordinator,
    desired: RouterDesired,
    network: &dyn NetworkProvider,
) -> Result<()> {
    // A missing adapter cannot be repaired by writes. Check before opening a
    // repair journal: compensation would otherwise reconfigure healthy LAN
    // services and generate new kernel events on every unsuccessful pass.
    let missing =
        super::router_startup::missing_router_repair_interfaces(&desired, network).await?;
    if let Some(interface) = missing.first() {
        router.cleanup_removed_dataplane(&desired).await?;
        return Err(crate::firewall::RouterDataplaneInterfaceMissing {
            role: "router".into(),
            interface: interface.clone(),
        }
        .into());
    }
    router.reconcile_dataplane(desired).await
}

#[allow(clippy::too_many_arguments)]
/// Perform one desired-state pass across interface, DHCP and Wi-Fi services.
/// Caller must hold the runtime mutation gate; this function does not acquire it.
/// Check commit/recovery fences before subsystem writes and retry interface
/// recovery first. Return per-interface failures for the supervisor to retry;
/// global observation/recovery errors abort the pass. Presence notifications
/// and later supervisor passes, rather than this function, schedule further work.
pub(super) async fn reconcile_network_runtime_once<
    D: DhcpRuntimeReconciler,
    W: WifiRuntimeReconciler,
    C: WifiRuntimeReconciler,
    L: DhcpClientRuntimeReconciler,
>(
    desired: &DesiredNetworkState,
    journal: &AddressOwnershipJournal,
    network: Arc<dyn NetworkProvider>,
    dhcp: &D,
    wifi: Option<&W>,
    wifi_client: Option<&C>,
    dhcp_client: Option<&L>,
) -> Result<BTreeMap<String, String>> {
    desired.recovery().check_commit(desired.state_dir())?;
    let pass_version = desired.version();
    let effective = desired.effective().await?;
    crate::wifi::policy::WifiRadioPolicy::validate(&effective.network, |name| {
        network.wireless_phy(name)
    })?;
    let mut failures: BTreeMap<String, String> = BTreeMap::new();
    let interface_manager = InterfaceManager::new_with_mutation_locks(
        network.clone(),
        journal.clone(),
        desired.recovery().address_locks(),
    );
    let wifi_runtime_dirs = crate::wifi::WifiRuntimeDirs::new(
        &effective.wifi.runtime_dir,
        &effective.wifi_client.runtime_dir,
    );
    // Recovery restores current-format secrets under the same reservation as credential edits.
    // This writer precedes interface lanes: recovery must skip transaction-owned
    // scopes with try_lock. See docs/architecture.md, "Interface lock ordering".
    let credential_updates = desired.credential_updates.write().await;
    crate::core::transaction::retry_interface_recovery(
        desired.recovery(),
        desired.state_dir(),
        &interface_manager,
        &desired.committed_overrides().await,
        &wifi_runtime_dirs,
        desired,
    )
    .await?;
    drop(credential_updates);
    crate::core::transaction::publish_interface_restorations(desired).await?;
    // Clean up modes withdrawn by rollback, Forget, or base-file edits. Stop
    // consumers before deleting the link, and re-read intent under reservations.
    for parent in crate::wifi::concurrent::recorded_parents(desired.state_dir()).await? {
        let ap = crate::wifi::concurrent::ap_name(&parent);
        let _radio = match network.wireless_phy(&parent) {
            Some(phy) => Some(desired.radio_locks.lock(&phy).await),
            None => None,
        };
        let _parent_lane = desired.runtime_locks.lock(&parent).await;
        let _ap_lane = desired.runtime_locks.lock(&ap).await;
        if desired
            .recovery()
            .check_scope(desired.state_dir(), Some(&parent))
            .is_err()
            || desired
                .recovery()
                .check_scope(desired.state_dir(), Some(&ap))
                .is_err()
        {
            continue;
        }
        let latest = desired.effective().await?;
        if latest
            .network
            .interfaces
            .get(&parent)
            .is_some_and(|c| c.wifi_concurrent)
        {
            continue;
        }
        let disabled = InterfaceConfig {
            wifi_concurrent: false,
            randomize_mac: false,
            mac_address: None,
            role: crate::config::InterfaceRole::None,
            managed: false,
            ipv4: None,
            dhcp: None,
            dhcp_client: None,
            wifi: None,
            wifi_client: None,
        };
        let cleanup: Result<()> = async {
            dhcp.disable(&ap).await?;
            if let Some(client) = dhcp_client {
                client.disable(&ap).await?;
            }
            if let Some(client) = wifi_client {
                client.reconcile_interface(&ap, &disabled).await?;
            }
            if let Some(ap_runtime) = wifi {
                ap_runtime.reconcile_interface(&ap, &disabled).await?;
            }
            crate::wifi::concurrent::remove_ap(desired.state_dir(), &parent).await?;
            Ok(())
        }
        .await;
        if let Err(error) = cleanup {
            desired.record_failure_kind(pass_version, &parent, &error);
            desired.record_failure_kind(pass_version, &ap, &error);
            failures.insert(parent, format!("{error:#}"));
            failures.insert(ap, format!("{error:#}"));
        }
    }
    let observed_interfaces: HashMap<_, _> = network
        .list_interfaces()
        .await?
        .into_iter()
        .map(|interface| (interface.name.clone(), interface))
        .collect();

    desired.record_interface_presence(
        effective.network.interfaces.keys().cloned(),
        &observed_interfaces.keys().cloned().collect(),
    );
    let mut observed_interfaces = Arc::new(observed_interfaces);
    let mut observation_version = pass_version;
    let mut changes = desired.intent_changes();
    let mut running = std::collections::HashSet::new();
    // Failed dependency cleanup must not be retried inside the same pass or
    // overwritten by a successful no-op on the derived AP. Independent scopes
    // still converge and receive their own results.
    let cleanup_failed: std::collections::HashSet<_> = failures.keys().cloned().collect();
    let mut completed = HashMap::new();
    let mut jobs = FuturesUnordered::new();
    let mut global_error = None;
    let run = |name: String, version: u64, observed: Arc<HashMap<String, NetworkInterface>>| {
        let network = network.clone();
        async move {
            let (version, result) = reconcile_interface_runtime_once(
                desired,
                journal,
                network,
                dhcp,
                wifi.map(|runtime| runtime as &dyn WifiRuntimeReconciler),
                wifi_client.map(|runtime| runtime as &dyn WifiRuntimeReconciler),
                dhcp_client.map(|runtime| runtime as &dyn DhcpClientRuntimeReconciler),
                &name,
                version,
                observed,
            )
            .await;
            (name, version, result)
        }
        .boxed()
    };
    type JobResult = (String, u64, Option<Result<()>>);
    let mut finished = Vec::<JobResult>::new();
    loop {
        let version = desired.version();
        // Observation and interface jobs share the netlink request lock. A job
        // can hold it across a socket read when another interface rolls back.
        // Keep polling the jobs while refreshing, or the lock owner cannot run.
        let mut target = None;
        if global_error.is_none() {
            let refresh = async {
                if observation_version != version {
                    observed_interfaces = Arc::new(
                        network
                            .list_interfaces()
                            .await?
                            .into_iter()
                            .map(|interface| (interface.name.clone(), interface))
                            .collect(),
                    );
                    observation_version = version;
                }
                desired.effective().await
            };
            tokio::pin!(refresh);
            loop {
                tokio::select! {
                    biased;
                    result = &mut refresh => {
                        match result {
                            Ok(config) => target = Some(config),
                            Err(error) => global_error = Some(error),
                        }
                        break;
                    }
                    Some(done) = jobs.next(), if !jobs.is_empty() => finished.push(done),
                }
            }
        }

        for (name, job_version, result) in finished.drain(..) {
            running.remove(&name);
            if let Some(result) = result {
                completed.insert(name.clone(), job_version);
                match result {
                    Ok(()) => {
                        failures.remove(&name);
                    }
                    Err(error) => {
                        desired.record_failure_kind(pass_version, &name, &error);
                        failures.insert(name, format!("{error:#}"));
                    }
                }
            }
        }
        // On observation failure, drain all in-flight writes before returning.
        if let Some(effective) = target {
            if desired.version() != version {
                continue;
            }
            for name in effective.network.interfaces.keys() {
                if !cleanup_failed.contains(name)
                    && !running.contains(name)
                    && completed.get(name) != Some(&version)
                {
                    running.insert(name.clone());
                    jobs.push(run(name.clone(), version, observed_interfaces.clone()));
                }
            }
        }
        if jobs.is_empty() {
            break;
        }
        tokio::select! {
            Some(done) = jobs.next() => finished.push(done),
            _ = changes.changed() => {}
        }
    }
    match global_error {
        Some(error) => Err(error),
        None => Ok(failures),
    }
}

#[cfg(test)]
mod convergence_log_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn persistent_failure_is_bounded_and_transitions_are_immediate() {
        let mut log = ConvergenceLog::default();
        let failure = || Err(anyhow::anyhow!("adapter missing"));
        log.report(&failure());
        for _ in 0..1000 {
            log.report(&failure());
        }
        assert_eq!(log.last.as_ref().unwrap().2, 1000);
        time::advance(Duration::from_secs(300)).await;
        log.report(&failure());
        assert_eq!(log.last.as_ref().unwrap().2, 0);
        log.report(&Err(anyhow::anyhow!("different failure")));
        assert_eq!(log.last.as_ref().unwrap().0, "different failure");
        log.report(&Ok(()));
        assert!(log.last.is_none());
        log.report(&failure());
        assert_eq!(log.last.as_ref().unwrap().2, 0);
    }
}
