//! Background tasks: event-driven convergence, process liveness and router audit.
use super::*;

const PROCESS_LIVENESS_INTERVAL: Duration = Duration::from_secs(1);

const ROUTER_DATAPLANE_INTEGRITY_INTERVAL: Duration = Duration::from_secs(15);

const NETWORK_RECONCILE_RETRY_BASE: Duration = Duration::from_secs(1);

const NETWORK_RECONCILE_RETRY_MAX: Duration = Duration::from_secs(30);

/// Converge the machine towards the desired state, driven by events.
///
/// Successful passes wait for events. Failed passes also retry with bounded
/// backoff, since transient I/O failures can clear without a notification.
/// Changes that can make interface state disagree announce themselves:
///
/// - the desired state moved (an override was written),
/// - rtnetlink state moved (link, address, route or policy rule),
/// - notifications were dropped, so an unknown amount of the above happened.
///
/// nftables has no rtnetlink notification, so router dataplane integrity is
/// audited separately at a low cadence without polling all interface state.
#[allow(clippy::too_many_arguments)]
/// Attach the desired-state converger synchronously and spawn startup/event
/// passes. The task owns a shared mutation gate during each pass and retries
/// transient failures with backoff, reacting to device and recovery events.
/// The caller must signal shutdown and join it before final cleanup.
pub(in crate::app) fn spawn_runtime_network_reconcile(
    desired: DesiredNetworkState,
    journal: AddressOwnershipJournal,
    network: Arc<dyn NetworkProvider>,
    dhcp: DhcpSupervisor,
    wifi: Option<HostapdSupervisor>,
    wifi_client: Option<WifiClientSupervisor>,
    dhcp_client: DhcpClientSupervisor,
    network_mutations: Arc<NetworkMutationGate>,
    router: Option<RouterTransactionCoordinator>,
    kernel_events: mpsc::UnboundedReceiver<KernelEvent>,
    shutdown: watch::Receiver<bool>,
) -> JoinHandle<Result<()>> {
    let recovery_events = desired.recovery().subscribe();
    spawn_runtime_network_reconcile_with_recovery_events(
        desired,
        journal,
        network,
        dhcp,
        wifi,
        wifi_client,
        dhcp_client,
        network_mutations,
        router,
        kernel_events,
        recovery_events,
        shutdown,
    )
}

#[allow(clippy::too_many_arguments)]
/// Spawn convergence using explicit device/recovery event receivers. Attach
/// before returning so API admission sees an active converger. Shared runtime
/// gate excludes direct exclusive mutations; router-busy state skips competing
/// router writes. Retry failed passes until shutdown; caller joins the handle.
pub(in crate::app) fn spawn_runtime_network_reconcile_with_recovery_events(
    desired: DesiredNetworkState,
    journal: AddressOwnershipJournal,
    network: Arc<dyn NetworkProvider>,
    dhcp: DhcpSupervisor,
    wifi: Option<HostapdSupervisor>,
    wifi_client: Option<WifiClientSupervisor>,
    dhcp_client: DhcpClientSupervisor,
    network_mutations: Arc<NetworkMutationGate>,
    router: Option<RouterTransactionCoordinator>,
    mut kernel_events: mpsc::UnboundedReceiver<KernelEvent>,
    mut recovery_events: watch::Receiver<u64>,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<Result<()>> {
    // Attach synchronously, before the task is scheduled. Once the API is
    // serving, a transaction must never observe daemon state as `Detached`
    // merely because Tokio has not polled the reconciler yet.
    desired.attach_converger();
    tokio::spawn(async move {
        let mut retry_delay = NETWORK_RECONCILE_RETRY_BASE;
        let mut router_log = ConvergenceLog::default();
        'converge: loop {
            if shutdown_requested(&shutdown) {
                break;
            }

            // Converge first, wait second: the daemon has to reach the desired
            // state at startup without something having to happen first.
            //
            // Read the version before the pass, publish it after: the report
            // then says which proposals this pass had actually seen, so a
            // caller cannot mistake an older pass for an answer about its own
            // change.
            let version = desired.version();
            let (result, router_busy, router_retry_needed) = {
                // Interface transactions are themselves driven by this
                // converger, so both use a shared/read gate. Direct API and
                // router mutations take the exclusive/write side. This keeps
                // convergence alive for tentative interface state while
                // preventing it from racing a direct mutation.
                let _network_mutation = network_mutations.converge().await;
                let router_busy = WriteAdmission::background(&desired, router.as_ref())
                    .admit(Needs::convergence())
                    .await
                    .is_err();
                if router_busy {
                    (None, true, false)
                } else {
                    let result = reconcile_network_runtime_once(
                        &desired,
                        &journal,
                        network.clone(),
                        &dhcp,
                        wifi.as_ref(),
                        wifi_client.as_ref(),
                        Some(&dhcp_client),
                    )
                    .await;
                    // Tentative interface state is owned by its transaction.
                    // Router drift repair runs only against settled intent.
                    let mut router_retry_needed = false;
                    if !desired.has_pending().await {
                        if let Some(router) = &router {
                            let repair = async {
                                let effective = desired.effective().await?;
                                reconcile_router_dataplane(
                                    router,
                                    RouterDesired::from_effective_config(&effective)?,
                                    network.as_ref(),
                                )
                                .await
                            }
                            .await;
                            router_retry_needed = repair.is_err();
                            router_log.report(&repair);
                        }
                    }
                    (Some(result), false, router_retry_needed)
                }
            };
            // Journal retirement performed by this pass publishes recovery
            // receipts too. Acknowledge those before waiting so a failed
            // repair cannot use its own cleanup notification to bypass backoff.
            recovery_events.borrow_and_update();
            let retry_needed = router_retry_needed
                || match &result {
                    Some(Ok(failures)) => !failures.is_empty(),
                    Some(Err(_)) => true,
                    None => false,
                };
            let retry_at = time::Instant::now() + retry_delay;
            retry_delay = if retry_needed {
                (retry_delay * 2).min(NETWORK_RECONCILE_RETRY_MAX)
            } else {
                NETWORK_RECONCILE_RETRY_BASE
            };
            if let Some(result) = result {
                if let Err(error) = &result {
                    tracing::warn!(error = %format!("{error:#}"), "runtime interface reconcile pass failed");
                }
                desired.report_result(version, result);
            } else {
                tracing::debug!("runtime reconcile suspended while a router transaction is pending recovery/confirmation");
            }

            loop {
                tokio::select! {
                event = kernel_events.recv() => match event {
                    Some(_) => {
                        // A single `ip addr add` is several netlink messages, and
                        // the daemon's own writes are echoed back to it. Collapse
                        // whatever queued up into the one pass that follows —
                        // convergence re-reads everything anyway.
                        while kernel_events.try_recv().is_ok() {}
                        // Failed repairs can echo their own writes back to us.
                        // Keep draining notifications, but respect the retry
                        // deadline. New operator intent still wakes us below.
                        if !retry_needed { break; }
                    }
                    None => {
                        let message =
                            "kernel change notifications stopped; nothing can be converged any more";
                        desired.fail_converger(message);
                        tracing::error!("{message}");
                        bail!(message);
                    }
                },
                () = desired.changed() => {
                    retry_delay = NETWORK_RECONCILE_RETRY_BASE;
                    break;
                }
                _ = recovery_events.changed() => { break; }
                () = time::sleep_until(retry_at), if retry_needed => { break; }
                // I/O failures may clear without a kernel notification. Retry
                // unresolved startup snapshots even while the network is quiet.
                () = time::sleep(Duration::from_secs(30)),
                    if !router_busy && !desired.recovery().blocked_interfaces(desired.state_dir()).is_empty() => { break; }
                () = async {
                    if let Some(router) = &router {
                        router.wait_until_idle().await;
                    }
                }, if router_busy => { break; }
                changed = shutdown.changed() => match changed {
                    Ok(()) if shutdown_requested(&shutdown) => break 'converge,
                    Ok(()) => { break; }
                    Err(_) => break 'converge,
                }
                }
            }
        }
        desired.stop_converger();
        Ok(())
    })
}

/// One pass of "is everything we spawned still running".
///
/// Split from the task that drives it so it can be exercised against fakes.
pub(in crate::app) async fn check_process_liveness<D, W, C, L>(
    desired_config: Option<&AppConfig>,
    dhcp: Option<&D>,
    wifi: Option<&W>,
    wifi_client: Option<&C>,
    dhcp_client: Option<&L>,
    logs: &mut std::collections::HashMap<String, ConvergenceLog>,
) where
    D: DhcpRuntimeReconciler,
    W: WifiRuntimeReconciler,
    C: WifiRuntimeReconciler,
    L: DhcpClientRuntimeReconciler,
{
    if let Some(dhcp) = dhcp {
        if let Err(error) = dhcp.ensure_runtime_alive().await {
            tracing::warn!(error = %format!("{error:#}"), "failed to restart the shared DHCP runtime");
        }
    }
    if let Some(wifi) = wifi {
        let result = match desired_config {
            Some(config) => wifi.ensure_alive_for_config(config).await,
            None => wifi.ensure_alive().await,
        };
        if let Err(error) = result {
            tracing::warn!(error = %format!("{error:#}"), "failed to check Wi-Fi access point liveness");
        }
    }
    if let Some(wifi_client) = wifi_client {
        let result = match desired_config {
            Some(config) => wifi_client.ensure_alive_for_config(config).await,
            None => wifi_client.ensure_alive().await,
        };
        if let Err(error) = result {
            tracing::warn!(error = %format!("{error:#}"), "failed to check Wi-Fi client liveness");
        }
    }
    if let (Some(wifi_client), Some(dhcp_client)) = (wifi_client, dhcp_client) {
        for spec in dhcp_client.specs().await {
            if let Some(config) = desired_config {
                let expected = config
                    .network
                    .interfaces
                    .get(&spec.interface)
                    .and_then(|config| {
                        DhcpClientSpec::from_interface_config(&spec.interface, config)
                            .ok()
                            .flatten()
                    });
                if expected.as_ref() != Some(&spec) {
                    continue;
                }
            }
            let link_ready = match desired_config {
                Some(config) => {
                    wifi_client
                        .association_ready_for_config(&spec.interface, config)
                        .await
                }
                None => wifi_client.association_ready(&spec.interface).await,
            };
            if let Some(link_ready) = link_ready {
                let interface = spec.interface.clone();
                let result = dhcp_client.reconcile(spec, link_ready).await;
                let report = |error: &anyhow::Error| {
                    tracing::warn!(%interface, error = %format!("{error:#}"), "DHCP client liveness reconcile failed");
                };
                logs.entry(interface.clone())
                    .or_default()
                    .report_with(&result, report);
            }
        }
    }
    if let Some(dhcp_client) = dhcp_client {
        let result = match desired_config {
            Some(config) => dhcp_client.ensure_alive_for_config(config).await,
            None => dhcp_client.ensure_alive().await,
        };
        if let Err(error) = result {
            tracing::warn!(error = %format!("{error:#}"), "failed to check DHCP client liveness");
        }
    }
}

/// Retain only scopes whose recovery permits autonomous runtime writes. Shared
/// DHCP restart rebuilds all its handlers, so defer it if any server is fenced.
pub(in crate::app) fn liveness_config(
    desired: &DesiredNetworkState,
    mut config: AppConfig,
) -> (AppConfig, bool) {
    let blocked: std::collections::HashSet<_> = config
        .network
        .interfaces
        .keys()
        .filter(|name| {
            desired
                .recovery()
                .check_scope(desired.state_dir(), Some(name))
                .is_err()
        })
        .cloned()
        .collect();
    let mut shared_dhcp_allowed = true;
    let network = config.network.clone();
    config.network.interfaces.retain(|name, interface| {
        let allowed = !(blocked.contains(name)
            || interface.wifi_concurrent
                && blocked.contains(&crate::wifi::concurrent::ap_name(name))
            || crate::wifi::concurrent::parent_for(&network, name)
                .is_some_and(|parent| blocked.contains(parent)));
        if !allowed && interface.dhcp.is_some() {
            shared_dhcp_allowed = false;
        }
        allowed
    });
    (config, shared_dhcp_allowed)
}

/// Monitor supervised network processes and retry recoverable failures until shutdown.
#[allow(clippy::too_many_arguments)]
pub(in crate::app) fn spawn_process_liveness_checks(
    desired: DesiredNetworkState,
    state_dir: std::path::PathBuf,
    dhcp: DhcpSupervisor,
    wifi: Option<HostapdSupervisor>,
    wifi_client: Option<WifiClientSupervisor>,
    dhcp_client: DhcpClientSupervisor,
    network_mutations: Arc<NetworkMutationGate>,
    router: Option<RouterTransactionCoordinator>,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut association_events = wifi_client
            .as_ref()
            .map(|wifi| wifi.subscribe_association_changes());
        let mut interval = time::interval(PROCESS_LIVENESS_INTERVAL);
        let mut dhcp_logs = std::collections::HashMap::new();
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                event = async {
                    match association_events.as_mut() {
                        Some(receiver) => receiver.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if matches!(event, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                        association_events = None;
                    }
                    if let Ok((interface, pid)) = event {
                        let _network_mutation = network_mutations.execute().await;
                        if WriteAdmission::background(&desired, router.as_ref())
                            .admit(Needs::interface_event(&interface)).await.is_err() { continue; }
                        if let Some(wifi) = &wifi_client {
                            // Re-read status under the gate: queued events may belong to a
                            // replaced supplicant or precede a network transaction.
                            if let Some(status) = wifi.status(&interface).await.filter(|status| status.pid == pid) {
                                let Some(link_ready) = status.wpa_state.association_ready() else { continue; };
                                if let Ok(config) = desired.effective().await {
                                    if let Some(config) = config.network.interfaces.get(&interface) {
                                        let client = crate::wifi::WifiClientSpec::from_interface_config(&interface, config).ok().flatten();
                                        if client.as_ref() == Some(&status.spec) {
                                            if let Ok(Some(spec)) = DhcpClientSpec::from_interface_config(&interface, config) {
                                                dhcp_client.reconcile_with_link_ready(spec, link_ready).await;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                _ = interval.tick() => {
                    if shutdown_requested(&shutdown) {
                        break;
                    }
                    // Liveness checks can restart or reconfigure supervised
                    // runtimes. Keep them exclusive with desired-state convergence:
                    // otherwise a DHCP/Wi-Fi readiness pass can replay state it
                    // observed just before a transaction converged.
                    let _network_mutation = network_mutations.execute().await;
                    if let Err(refusal) = WriteAdmission::background(&desired, router.as_ref())
                        .admit(Needs::process_liveness()).await {
                        tracing::debug!(%refusal, "process liveness mutations suspended");
                        continue;
                    }
                    let config = match desired.effective().await {
                        Ok(config) => config,
                        Err(error) => { tracing::warn!(error = %format!("{error:#}"), "process restart blocked by invalid desired state"); continue; }
                    };
                    let (config, shared_dhcp_allowed) = liveness_config(&desired, config);
                    let shared_dhcp_allowed = shared_dhcp_allowed
                        && dhcp.configured_interfaces().await.iter().all(|name|
                            desired.recovery().check_scope(&state_dir, Some(name)).is_ok());
                    if config.network.interfaces.values().any(|c| c.wifi_concurrent) {
                        desired.request_convergence();
                    }
                    let wifi_admitted = match crate::wifi::policy::WifiRadioPolicy::validate_system(&config.network) {
                            Ok(()) => true,
                            Err(error) => {
                                tracing::warn!(error = %format!("{error:#}"), "Wi-Fi process restart blocked by radio policy");
                                false
                            }
                        };
                    // Drop retired interfaces so log state cannot grow with old intent.
                    dhcp_logs.retain(|name, _| config.network.interfaces.contains_key(name));
                    check_process_liveness(
                        Some(&config),
                        shared_dhcp_allowed.then_some(&dhcp),
                        wifi.as_ref().filter(|_| wifi_admitted),
                        wifi_client.as_ref().filter(|_| wifi_admitted),
                        Some(&dhcp_client),
                        &mut dhcp_logs,
                    )
                    .await;
                }
                changed = shutdown.changed() => match changed {
                    Ok(()) if shutdown_requested(&shutdown) => break,
                    Ok(()) => {}
                    Err(_) => break,
                }
            }
        }
    })
}

/// Monitor committed route and firewall state and repair drift under the mutation gate.
pub(in crate::app) fn spawn_router_dataplane_integrity_checks(
    desired: DesiredNetworkState,
    overrides: RuntimeOverrideManager,
    network_provider: Arc<dyn NetworkProvider>,
    network_mutations: Arc<NetworkMutationGate>,
    router: Option<RouterTransactionCoordinator>,
    vpn_policy: Option<Arc<ProductionVpnPolicyManager>>,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if router.is_none() && vpn_policy.is_none() {
            return;
        }
        let mut router_log = ConvergenceLog::default();
        let mut interval = time::interval(ROUTER_DATAPLANE_INTEGRITY_INTERVAL);
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // Startup already performs an explicit repair; wait a full interval
        // before the first integrity audit rather than duplicating it.
        interval.tick().await;

        loop {
            tokio::select! {
                _ = interval.tick() => {
                    if shutdown_requested(&shutdown) { break; }
                    // This audit is an autonomous writer when it repairs drift.
                    // Take exclusive runtime execution so it cannot race interface
                    // convergence or another background repair pass.
                    let _network_mutation = network_mutations.execute().await;
                    if WriteAdmission::background(&desired, router.as_ref())
                        .admit(Needs::router_audit()).await.is_err() { continue; }
                    let result = async {
                        let effective = desired.effective().await?;
                        let router_desired = RouterDesired::from_effective_config(&effective)?;
                        if let Some(router) = &router {
                            reconcile_router_dataplane(
                                router, router_desired.clone(), network_provider.as_ref(),
                            ).await?;
                        }

                        // The legacy single-hop VPN policy owns the same hop-0
                        // reserved namespace as the router VPN chain. Audit it
                        // only when no chain is configured, so the two
                        // coexistence paths never repair over one another.
                        if effective.vpn.enabled && effective.vpn.standalone.is_none()
                            && router_desired.vpn_chain.is_empty() {
                            if let Some(policy) = &vpn_policy {
                                match overrides.effective_vpn_mode().await {
                                    VpnPolicyMode::Vpn => {
                                        let wanted = vpn_policy_desired(&effective).ok_or_else(|| {
                                            anyhow::anyhow!(
                                                "VPN policy mode is vpn but effective config has no protected subnets"
                                            )
                                        })?;
                                        if policy.health(&wanted).await.is_err() {
                                            policy.activate(&wanted).await?;
                                        }
                                    }
                                    VpnPolicyMode::Direct => {
                                        if policy.health_inactive().await.is_err() {
                                            let target = vpn_policy_desired(&effective)
                                                .unwrap_or_else(vpn_policy_teardown_target);
                                            policy.deactivate(&target).await?;
                                        }
                                    }
                                }
                            }
                        }
                        Ok::<_, anyhow::Error>(())
                    }.await;
                    router_log.report(&result);
                }
                changed = shutdown.changed() => match changed {
                    Ok(()) if shutdown_requested(&shutdown) => break,
                    Ok(()) => {}
                    Err(_) => break,
                }
            }
        }
    })
}
