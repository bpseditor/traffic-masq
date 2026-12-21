//! Converge one interface and its consumers under its lane.
use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum DhcpReconcileAction {
    Keep,
    Configure(DhcpServiceSpec),
    Disable,
}

pub(in crate::app) fn interface_needs_reapply(
    interface: &NetworkInterface,
    current_addresses: &[Ipv4AddressInfo],
    config: &InterfaceConfig,
    ownership_tagging_available: bool,
) -> bool {
    if !interface.is_up {
        return true;
    }

    if crate::core::interface::owns_dynamic_ipv4(config) {
        return false;
    }

    let desired = config
        .ipv4
        .map(|network| (network.addr(), network.prefix_len()));

    if current_addresses
        .iter()
        .any(|address| Some((address.address, address.prefix_len)) != desired)
    {
        return true;
    }

    match desired {
        Some((address, prefix_len)) => {
            let existing = current_addresses
                .iter()
                .find(|current| current.address == address && current.prefix_len == prefix_len);
            match existing {
                // The address is there but is not tagged as ours. Claiming it
                // is the whole of the work, and it is not optional: without the
                // tag we cannot later prove we put it there, and the interface
                // becomes one we refuse to stop managing.
                Some(existing) => {
                    ownership_tagging_available
                        && existing.owner() != AddressOwner::TrafficMasqStatic
                }
                None => true,
            }
        }
        None => false,
    }
}

pub(in crate::app) fn plan_dhcp_reconcile(
    desired: Option<DhcpServiceSpec>,
    current: Option<DhcpServiceSpec>,
    interface_present: bool,
    ipv4_ready: bool,
    binding_stale: bool,
) -> DhcpReconcileAction {
    match desired {
        None => {
            if current.is_some() {
                DhcpReconcileAction::Disable
            } else {
                DhcpReconcileAction::Keep
            }
        }
        Some(_) if !interface_present || !ipv4_ready => {
            if current.is_some() {
                DhcpReconcileAction::Disable
            } else {
                DhcpReconcileAction::Keep
            }
        }
        Some(spec) => {
            if current.as_ref() != Some(&spec) || binding_stale {
                DhcpReconcileAction::Configure(spec)
            } else {
                DhcpReconcileAction::Keep
            }
        }
    }
}

pub(super) async fn apply_dhcp_reconcile_action<D: DhcpRuntimeReconciler + ?Sized>(
    dhcp: &D,
    interface: &str,
    action: DhcpReconcileAction,
) -> Result<()> {
    match action {
        DhcpReconcileAction::Keep => {}
        DhcpReconcileAction::Configure(spec) => dhcp.reconcile(spec).await?,
        DhcpReconcileAction::Disable => {
            dhcp.disable(interface).await?;
        }
    }
    Ok(())
}

pub(super) async fn reconcile_dhcp_client<L: DhcpClientRuntimeReconciler + ?Sized>(
    client: &L,
    interface: &str,
    config: &InterfaceConfig,
    link_ready: Option<bool>,
) -> Result<()> {
    match DhcpClientSpec::from_interface_config(interface, config)? {
        Some(spec) => {
            // Retry convergence without changing DHCP when association is unknown.
            let link_ready = link_ready.context("Wi-Fi association status is unavailable")?;
            client.reconcile(spec, link_ready).await?;
        }
        None => {
            client.disable(interface).await?;
        }
    }
    Ok(())
}

/// The radio whose reservation covers work on this interface.
///
/// A virtual AP has no radio of its own until it is created, and both its job
/// and its parent's create it. Resolve it through the parent: without a shared
/// reservation they race, and the loser fails with "device busy".
pub(in crate::app) async fn radio_for(
    desired: &DesiredNetworkState,
    network: &dyn NetworkProvider,
    name: &str,
) -> Option<String> {
    let parent = desired.effective().await.ok().and_then(|effective| {
        crate::wifi::concurrent::parent_for(&effective.network, name).map(str::to_owned)
    });
    network.wireless_phy(parent.as_deref().unwrap_or(name))
}

/// One lane owns all consumers of an interface. Radios are also serialized so
/// AP/STA transitions cannot overlap on a shared PHY. Read intent only after
/// acquiring those reservations; a queued job must never replay an old snapshot.
#[allow(clippy::too_many_arguments)]
pub(super) async fn reconcile_interface_runtime_once(
    desired: &DesiredNetworkState,
    journal: &AddressOwnershipJournal,
    network: Arc<dyn NetworkProvider>,
    dhcp: &dyn DhcpRuntimeReconciler,
    wifi: Option<&dyn WifiRuntimeReconciler>,
    wifi_client: Option<&dyn WifiRuntimeReconciler>,
    dhcp_client: Option<&dyn DhcpClientRuntimeReconciler>,
    name: &str,
    version: u64,
    observed_interfaces: Arc<HashMap<String, NetworkInterface>>,
) -> (u64, Option<Result<()>>) {
    let phy = radio_for(desired, network.as_ref(), name).await;
    let _radio = match phy {
        Some(phy) => Some(desired.radio_locks.lock(&phy).await),
        None => None,
    };
    let _lane = desired.runtime_locks.lock(name).await;
    if desired.version() != version {
        // A queued radio/lane changed while we waited. Reschedule it with the
        // current intent and a fresh shared device observation.
        return (version, None);
    }
    let revision = desired.interface_revision(name);
    let operation = desired.operation_for(name).await;
    let token = operation.as_ref().map(|(token, _)| token.clone());
    let diagnostic = operation
        .map(|(_, diagnostic)| diagnostic)
        .unwrap_or_else(|| {
            crate::logging::operation::Operation::new("reconcile", "converge_interface")
        });
    let restoration = desired
        .recovery()
        .interface_restoration(desired.state_dir(), name)
        .filter(|restoration| token.as_ref() == Some(&restoration.token));
    let started = time::Instant::now();
    let ensure_current = || -> Result<()> {
        desired
            .recovery()
            .check_scope(desired.state_dir(), Some(name))?;
        anyhow::ensure!(
            desired.interface_revision(name) == revision,
            "interface intent superseded"
        );
        Ok(())
    };
    let work = async {
        if let Some(restoration) = &restoration {
            let wait = restoration.wait();
            anyhow::ensure!(
                wait.is_zero(),
                "unfinished rollback; next attempt in {} s: {}",
                wait.as_secs().max(1),
                restoration.cause
            );
        }
        if token.is_some() {
            tracing::info!(
                interface = name,
                ?token,
                revision,
                "interface convergence started"
            );
        }
        desired.recovery().check_commit(desired.state_dir())?;
        let effective = desired.effective().await?;
        crate::wifi::policy::WifiRadioPolicy::validate_interface(
            &effective.network,
            name,
            |name| network.wireless_phy(name),
        )?;
        let Some(config) = effective.network.interfaces.get(name) else {
            return Ok(());
        };
        let management_allowlist = desired.management_allowlist().await;
        let restorations = desired.restorations().await;
        let interface_manager = InterfaceManager::new_with_mutation_locks(
            network.clone(),
            journal.clone(),
            desired.recovery().address_locks(),
        );
        let result: Result<()> = async {
            desired
                .recovery()
                .check_scope(&effective.runtime.state_dir, Some(name))?;
            // Applying a candidate requires connectivity before confirmation.
            // Canceling it restores configuration, not the availability of an
            // external Wi-Fi network or DHCP server.
            let restoring = restorations.contains_key(name);
            if let Some(parent) = crate::wifi::concurrent::parent_for(&effective.network, name) {
                // A derived managed output is intent, not permission to adopt
                // an unrelated link occupying its name. Verify before any writer.
                crate::wifi::concurrent::ensure_ap(desired.state_dir(), parent, network.as_ref())
                    .await?;
            }
            if config.wifi_concurrent {
                crate::wifi::concurrent::ensure_ap(desired.state_dir(), name, network.as_ref())
                    .await?;
            } else if crate::wifi::concurrent::has_record(desired.state_dir(), name).await? {
                let ap = crate::wifi::concurrent::ap_name(name);
                let _ap_lane = desired.runtime_locks.lock(&ap).await;
                let mut disabled = config.clone();
                disabled.managed = false;
                disabled.ipv4 = None;
                disabled.mac_address = None;
                disabled.randomize_mac = false;
                disabled.wifi = None;
                disabled.wifi_client = None;
                disabled.dhcp = None;
                disabled.dhcp_client = None;
                dhcp.disable(&ap).await?;
                if let Some(client) = dhcp_client {
                    client.disable(&ap).await?;
                }
                if let Some(client) = wifi_client {
                    client.reconcile_interface(&ap, &disabled).await?;
                }
                if let Some(runtime) = wifi {
                    runtime.reconcile_interface(&ap, &disabled).await?;
                }
                crate::wifi::concurrent::remove_ap(desired.state_dir(), name).await?;
            }
            let strict = desired.is_tentative(name).await && !restoring;
            let desired_dhcp = DhcpServiceSpec::from_interface_config(
                name,
                config,
                effective.dhcp.default_lease_seconds,
            )?;
            let mut current_dhcp = dhcp.spec(name).await;
            let Some(observed_interface) = observed_interfaces.get(name) else {
                apply_dhcp_reconcile_action(
                    dhcp,
                    name,
                    plan_dhcp_reconcile(desired_dhcp, current_dhcp, false, false, false),
                )
                .await?;
                if restoring {
                    // The vanished link has no kernel address state to replay.
                    // Stop surviving owned service tasks and leases before
                    // completing cancellation; committed intent can be edited
                    // or applied normally if the device returns later.
                    let disabled = InterfaceConfig {
                        wifi_concurrent: false,
                        randomize_mac: false,
                        mac_address: None,
                        managed: false,
                        ipv4: None,
                        dhcp: None,
                        dhcp_client: None,
                        wifi: None,
                        wifi_client: None,

                        role: config.role,
                    };
                    if let Some(client) = dhcp_client {
                        client.disable(name).await?;
                    }
                    if let Some(client) = wifi_client {
                        client.reconcile_interface(name, &disabled).await?;
                    }
                    if let Some(access_point) = wifi {
                        access_point.reconcile_interface(name, &disabled).await?;
                    }
                    return Ok(());
                }
                let desired_ipv4 = config
                    .ipv4
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "none".to_string());
                return Err(crate::core::recovery_control::failure(
                    crate::core::recovery_control::FailureKind::DeviceMissing,
                    format!(
                        "interface {name} is absent; convergence is deferred until it appears \
                     (desired: managed={}, role={:?}, ipv4={desired_ipv4}, dhcp_server={}, \
                     dhcp_client={}, wifi_ap={}, wifi_client={}). Check that the interface name \
                     exists and the device/link is present; if it was renamed or removed, update \
                     or remove its traffic-masq configuration",
                        config.managed,
                        config.role,
                        config.dhcp.is_some(),
                        config.dhcp_client.is_some(),
                        config.wifi.is_some(),
                        config.wifi_client.is_some(),
                    ),
                ));
            };

            ensure_current()?;
            // Hardware identity changes precede consumers: DHCP captures the MAC
            // when opening its runtime, and Wi-Fi daemons require a stable identity.
            if !restoring && (!config.randomize_mac || config.wifi_client.is_some()) {
                interface_manager.reset_mac_session(name).await;
            }
            let target_mac = match restorations.get(name) {
                Some(snapshot) => snapshot.mac_address,
                None => interface_manager.target_mac(name, config).await?,
            };
            let mac_change = match target_mac {
                Some(mac) => network.mac_address(name).await? != Some(mac.octets()),
                None => false,
            };
            if restoring || mac_change {
                if !restoring {
                    interface_manager
                        .plan_interface(
                            name,
                            config,
                            Some(config.role),
                            management_allowlist.contains(name),
                        )
                        .await?;
                }
                let mut stopped = config.clone();
                stopped.mac_address = None;
                stopped.randomize_mac = false;
                stopped.ipv4 = None;
                stopped.dhcp = None;
                stopped.dhcp_client = None;
                stopped.wifi = None;
                stopped.wifi_client = None;
                if let Some(client) = dhcp_client {
                    client.disable(name).await?;
                }
                apply_dhcp_reconcile_action(dhcp, name, DhcpReconcileAction::Disable).await?;
                current_dhcp = None;
                if let Some(client) = wifi_client {
                    crate::logging::operation::stage(
                        if restoring {
                            "stop_wifi_for_restore"
                        } else {
                            "stop_wifi_for_mac_change"
                        },
                        None,
                        client.reconcile_interface(name, &stopped),
                    )
                    .await?;
                }
                if let Some(access_point) = wifi {
                    access_point.reconcile_interface(name, &stopped).await?;
                }
                ensure_current()?;
                if let Some(snapshot) = restorations.get(name) {
                    // Replay link/address state before restarting consumers.
                    // Supplicant may choose a new per-connection MAC, and
                    // DHCP must acquire its lease against that final identity.
                    interface_manager
                        .rollback_transaction_snapshot(snapshot)
                        .await?;
                    interface_manager
                        .bind_restored_mac_session(name, observed_interface.index, config)
                        .await;
                } else if let Some(mac) = target_mac {
                    crate::logging::operation::stage(
                        "change_mac",
                        None,
                        interface_manager.apply_mac_address(name, mac),
                    )
                    .await?;
                }
            }
            ensure_current()?;
            // Release AP ownership before starting a station on the same radio.
            // Starting an AP still waits until after station teardown and IPv4.
            if config.wifi.is_none() {
                if let Some(access_point) = wifi {
                    access_point.reconcile_interface(name, config).await?;
                }
            }
            ensure_current()?;
            // Teardown and MAC changes can invalidate the earlier link snapshot.
            // Raise the link before consumers send packets, but leave address
            // reconciliation until the previous DHCP client has been stopped.
            if !restoring && config.managed {
                let current_link = network
                    .list_interfaces()
                    .await?
                    .into_iter()
                    .find(|link| link.name == name)
                    .ok_or_else(|| crate::netlink::MissingInterface {
                        interface: name.to_owned(),
                    })?;
                if !current_link.is_up {
                    interface_manager
                        .plan_interface(
                            name,
                            config,
                            Some(config.role),
                            management_allowlist.contains(name),
                        )
                        .await?;
                    crate::logging::operation::stage("raise_link", None, network.set_link_up(name))
                        .await?;
                }
            }
            ensure_current()?;
            if let Some(client) = wifi_client {
                crate::logging::operation::stage(
                    if config.wifi_client.is_some() {
                        "configure_wifi"
                    } else {
                        "remove_wifi_configuration"
                    },
                    None,
                    client.reconcile_interface(name, config),
                )
                .await?;
            } else {
                anyhow::ensure!(
                    config.wifi_client.is_none(),
                    "Wi-Fi client runtime is unavailable"
                );
            }
            ensure_current()?;
            // DHCP policy can outlive our station profile. Preserve it while
            // disconnected, and permit acquisition on an externally associated radio.
            let mut link_ready = if observed_interface.is_wireless && config.wifi_client.is_none() {
                Some(network.link_carrier(name).await?.unwrap_or(false))
            } else {
                Some(true)
            };
            if config.wifi_client.is_some() {
                crate::core::mutation::cancellable_wait(crate::logging::operation::stage(
                    "wait_association",
                    Some(crate::wifi::client::ASSOCIATION_READY_TIMEOUT),
                    async {
                        let deadline =
                            time::Instant::now() + crate::wifi::client::ASSOCIATION_READY_TIMEOUT;
                        loop {
                            ensure_current()?;
                            link_ready = match wifi_client {
                                Some(client) => client.association_ready(name).await,
                                None => None,
                            };
                            if link_ready == Some(true) || !strict {
                                break;
                            }
                            let expired = time::Instant::now() >= deadline;
                            let rejection = match wifi_client {
                                Some(client) => client.association_rejection(name).await,
                                None => None,
                            };
                            if let Some(rejection) =
                                rejection.filter(|r| expired || r.wrong_password())
                            {
                                anyhow::bail!("Wi-Fi connection on {name} failed: {rejection}");
                            }
                            anyhow::ensure!(
                                !expired,
                                "Wi-Fi on {name} did not connect in time. Check that the network is in range"
                            );
                            time::sleep(Duration::from_millis(20)).await;
                        }
                        Ok(())
                    },
                ))
                .await?;
            }
            ensure_current()?;
            if let Some(client) = dhcp_client {
                // Restoration has already stopped DHCP. Restore its waiting
                // configuration even if the restarted supplicant is unreachable.
                let ready_for_dhcp = if restoring {
                    Some(link_ready.unwrap_or(false))
                } else {
                    link_ready
                };
                reconcile_dhcp_client(client, name, config, ready_for_dhcp).await?;
            } else {
                anyhow::ensure!(
                    DhcpClientSpec::from_interface_config(name, config)?.is_none(),
                    "DHCP client runtime is unavailable"
                );
            }

            ensure_current()?;
            if !restoring {
                let current_link = network
                    .list_interfaces()
                    .await?
                    .into_iter()
                    .find(|link| link.name == name)
                    .ok_or_else(|| crate::netlink::MissingInterface {
                        interface: name.to_owned(),
                    })?;
                let current_addresses = network.list_ipv4_addresses(name).await?;
                let needs_apply = if config.managed {
                    // Foreign addresses are intentionally preserved; their presence
                    // must not cause an endless cycle of our own netlink events.
                    let mut relevant = Vec::new();
                    for address in &current_addresses {
                        if config.ipv4.is_some_and(|ip| {
                            ip.addr() == address.address && ip.prefix_len() == address.prefix_len
                        }) || interface_manager.owns_address(name, address).await
                        {
                            relevant.push(address.clone());
                        }
                    }
                    interface_needs_reapply(&current_link, &relevant, config, false)
                } else {
                    interface_manager
                        .owns_any_address(name, &current_addresses)
                        .await
                };
                if needs_apply {
                    interface_manager
                        .apply_interface(
                            name,
                            config,
                            Some(config.role),
                            management_allowlist.contains(name),
                        )
                        .await?;
                }
            }
            ensure_current()?;
            let (ipv4_ready, binding_stale) = if desired_dhcp.is_some() {
                interface_manager
                    .verify_configured_ipv4(name, config)
                    .await?;
                (true, dhcp.binding_stale(name).await?)
            } else {
                (false, false)
            };
            if config.wifi.is_some() {
                let access_point = wifi.context("Wi-Fi access point runtime is unavailable")?;
                if let Some(parent) = crate::wifi::concurrent::parent_for(&effective.network, name)
                {
                    let frequency = match wifi_client {
                        Some(client) => client.association_frequency(parent).await,
                        None => None,
                    };
                    let mut resolved = config.clone();
                    let Some(frequency) = frequency else {
                        resolved.wifi = None;
                        access_point.reconcile_interface(name, &resolved).await?;
                        bail!("virtual AP {name} is waiting for Wi-Fi connection on {parent}");
                    };
                    let result = async {
                        crate::wifi::concurrent::follow_channel(&mut resolved, frequency)?;
                        access_point.reconcile_interface(name, &resolved).await
                    }
                    .await;
                    if let Err(error) = result {
                        resolved.wifi = None;
                        access_point.reconcile_interface(name, &resolved).await?;
                        return Err(error);
                    }
                } else {
                    access_point.reconcile_interface(name, config).await?;
                }
            }
            ensure_current()?;
            apply_dhcp_reconcile_action(
                dhcp,
                name,
                plan_dhcp_reconcile(desired_dhcp, current_dhcp, true, ipv4_ready, binding_stale),
            )
            .await?;
            if strict
                && link_ready == Some(true)
                && DhcpClientSpec::from_interface_config(name, config)?.is_some()
            {
                if let Some(client) = dhcp_client {
                    crate::core::mutation::cancellable_wait(crate::logging::operation::stage(
                        "wait_dhcp",
                        Some(crate::dhcp::client::supervisor::LEASE_READY_TIMEOUT),
                        client.verify_ready(name),
                    ))
                    .await?;
                }
            }
            Ok(())
        }
        .await;

        if result.is_err() && token.is_some() {
            let observation_started = time::Instant::now();
            let snapshot = time::timeout(Duration::from_secs(1), async {
                let link = network
                    .list_interfaces()
                    .await
                    .ok()
                    .and_then(|links| links.into_iter().find(|link| link.name == name));
                let carrier = network.link_carrier(name).await.ok().flatten();
                let associated = match wifi_client {
                    Some(client) => client.association_ready(name).await,
                    None => None,
                };
                let wifi_state = match wifi_client {
                    Some(client) => client.diagnostic(name).await,
                    None => None,
                };
                let dhcp_state = match dhcp_client {
                    Some(client) => client.diagnostic(name).await,
                    None => None,
                };
                let rfkill_block_detected = crate::wifi::process::check_radio_unblocked(name)
                    .await
                    .is_err();
                (
                    link.map(|link| link.is_up),
                    carrier,
                    associated,
                    rfkill_block_detected,
                    wifi_state,
                    dhcp_state,
                )
            })
            .await;
            match snapshot {
                Ok((
                    admin_up,
                    carrier,
                    associated,
                    rfkill_block_detected,
                    wifi_state,
                    dhcp_state,
                )) => tracing::warn!(
                    interface = name,
                    ?token,
                    revision,
                    ?admin_up,
                    ?carrier,
                    ?associated,
                    rfkill_block_detected,
                    ?wifi_state,
                    ?dhcp_state,
                    observation_elapsed_ms = observation_started.elapsed().as_millis() as u64,
                    "interface failure observation"
                ),
                Err(_) => tracing::warn!(
                    interface = name,
                    ?token,
                    revision,
                    "interface failure observation timed out"
                ),
            }
        }
        if token.is_some() || result.is_err() {
            tracing::debug!(
                interface = name,
                ?token,
                revision,
                elapsed_ms = started.elapsed().as_millis() as u64,
                outcome = if result.is_ok() {
                    "completed"
                } else {
                    "failed"
                },
                "interface convergence finished"
            );
        }
        result
    };
    let outcome = match desired.cancellation_for(name).await {
        Some(cancelled) => {
            crate::core::mutation::cancellation_scope(cancelled, diagnostic.scope(work)).await
        }
        None => diagnostic.scope(work).await,
    };
    if desired.interface_revision(name) != revision {
        return (version, None);
    }
    if let Err(error) = &outcome {
        tracing::debug!(interface = %name, error = %format!("{error:#}"), "interface convergence incomplete");
    }
    desired.report_interface_result(name, version, &outcome);
    if let Some(restoration) = restoration.filter(|restoration| restoration.wait().is_zero()) {
        crate::core::transaction::settle_interface_restoration(
            desired,
            &restoration.token,
            name,
            &outcome,
        )
        .await;
    }
    (version, Some(outcome))
}
