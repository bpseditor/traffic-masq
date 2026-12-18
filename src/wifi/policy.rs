//! Radio admission shared by API transactions, autoconnect and reconciliation.
//! Shared radios require explicit Input + Output intent. Hardware admission is
//! performed before creating or starting the virtual AP.
use crate::config::{InterfaceConfig, NetworkConfig};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WifiRadioRole {
    Ap,
    Client,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("AP {ap_interface} and client {client_interface} share wireless PHY {phy}; enable Input + Output on the input and use its virtual AP, or select a separate physical radio")]
pub struct WifiRadioConflict {
    pub phy: String,
    pub ap_interface: String,
    pub client_interface: String,
}

pub struct WifiRadioPolicy;

impl WifiRadioPolicy {
    pub fn allocations(network: &NetworkConfig) -> Vec<(&str, WifiRadioRole)> {
        network
            .interfaces
            .iter()
            .filter(|(_, config)| config.managed)
            .flat_map(|(name, config)| {
                config
                    .wifi
                    .as_ref()
                    .map(|_| (name.as_str(), WifiRadioRole::Ap))
                    .into_iter()
                    .chain(
                        config
                            .wifi_client
                            .as_ref()
                            .map(|_| (name.as_str(), WifiRadioRole::Client)),
                    )
            })
            .collect()
    }

    pub fn validate_roles<'a>(
        allocations: impl IntoIterator<Item = (&'a str, WifiRadioRole)>,
        phy_for: impl Fn(&str) -> Option<String>,
    ) -> Result<(), WifiRadioConflict> {
        let mut radios = std::collections::BTreeMap::<String, Vec<(&str, WifiRadioRole)>>::new();
        for (interface, role) in allocations {
            // Absent interfaces have no physical allocation yet. Admission is
            // repeated during runtime reconciliation when devices appear.
            let Some(phy) = phy_for(interface) else {
                continue;
            };
            let radio = radios.entry(phy.clone()).or_default();
            if let Some(&(other, other_role)) =
                radio.iter().find(|(_, other_role)| *other_role != role)
            {
                let (ap, client) = if other_role == WifiRadioRole::Ap {
                    (other, interface)
                } else {
                    (interface, other)
                };
                return Err(WifiRadioConflict {
                    phy,
                    ap_interface: ap.into(),
                    client_interface: client.into(),
                });
            }
            radio.push((interface, role));
        }
        Ok(())
    }

    /// Every AP/client pair that would share a radio without being declared as
    /// Input + Output. Callers that converge running state use this to leave
    /// only the affected interfaces alone.
    pub fn conflicts(
        network: &NetworkConfig,
        phy_for: impl Fn(&str) -> Option<String>,
    ) -> Vec<WifiRadioConflict> {
        let allocations = Self::allocations(network);
        let of = |wanted| {
            allocations
                .iter()
                .filter(move |(_, role)| *role == wanted)
                .map(|(name, _)| *name)
        };
        let mut conflicts = Vec::new();
        // Only the explicitly paired AP/client may share a PHY. Other radios
        // retain the ordinary conflict checks, including third interfaces.
        for ap in of(WifiRadioRole::Ap) {
            for client in of(WifiRadioRole::Client) {
                let (Some(ap_phy), Some(client_phy)) = (phy_for(ap), phy_for(client)) else {
                    continue;
                };
                let paired = network.interfaces.get(client).is_some_and(|config| {
                    config.wifi_concurrent
                        && traffic_masq_protocol::concurrent_ap_name(client) == ap
                });
                if ap_phy == client_phy && !paired {
                    conflicts.push(WifiRadioConflict {
                        phy: ap_phy,
                        ap_interface: ap.into(),
                        client_interface: client.into(),
                    });
                }
            }
        }
        conflicts
    }

    /// Admission of a complete network: any conflict refuses it.
    pub fn validate(
        network: &NetworkConfig,
        phy_for: impl Fn(&str) -> Option<String>,
    ) -> Result<(), WifiRadioConflict> {
        Self::conflicts(network, phy_for)
            .into_iter()
            .next()
            .map_or(Ok(()), Err)
    }

    /// Admission of work on one interface. A conflict elsewhere must not stop
    /// an Ethernet port or another radio.
    pub fn validate_interface(
        network: &NetworkConfig,
        interface: &str,
        phy_for: impl Fn(&str) -> Option<String>,
    ) -> Result<(), WifiRadioConflict> {
        let paired_ap = traffic_masq_protocol::concurrent_ap_name(interface);
        Self::conflicts(network, phy_for)
            .into_iter()
            .find(|conflict| {
                [interface, paired_ap.as_str()].iter().any(|name| {
                    conflict.ap_interface == *name || conflict.client_interface == *name
                })
            })
            .map_or(Ok(()), Err)
    }

    pub fn validate_transition(
        network: &NetworkConfig,
        interface: &str,
        target: &InterfaceConfig,
        phy_for: impl Fn(&str) -> Option<String>,
    ) -> Result<(), WifiRadioConflict> {
        let mut candidate = network.clone();
        candidate
            .interfaces
            .insert(interface.to_owned(), target.clone());
        Self::validate(&candidate, phy_for)
    }

    pub fn validate_scan(
        network: &NetworkConfig,
        interface: &str,
        phy_for: impl Fn(&str) -> Option<String>,
    ) -> Result<(), WifiRadioConflict> {
        // A scan may launch a temporary station process. Include it even when
        // the interface has no committed station configuration yet.
        if network
            .interfaces
            .get(interface)
            .is_some_and(|config| config.wifi_concurrent)
        {
            Self::validate(network, &phy_for)?;
            let paired_ap = traffic_masq_protocol::concurrent_ap_name(interface);
            let mut allocations = Self::allocations(network);
            allocations.retain(|(name, role)| !(*name == paired_ap && *role == WifiRadioRole::Ap));
            allocations.push((interface, WifiRadioRole::Client));
            Self::validate_roles(allocations, phy_for)
        } else {
            let mut allocations = Self::allocations(network);
            allocations.push((interface, WifiRadioRole::Client));
            Self::validate_roles(allocations, phy_for)
        }
    }

    /// Withhold Wi-Fi intent from radios that cannot serve it, keeping the rest.
    pub fn without_conflicts(
        network: &NetworkConfig,
        phy_for: impl Fn(&str) -> Option<String>,
    ) -> (NetworkConfig, Vec<WifiRadioConflict>) {
        let conflicts = Self::conflicts(network, phy_for);
        let mut usable = network.clone();
        for conflict in &conflicts {
            for name in [&conflict.ap_interface, &conflict.client_interface] {
                if let Some(config) = usable.interfaces.get_mut(name) {
                    config.wifi = None;
                    config.wifi_client = None;
                }
            }
        }
        (usable, conflicts)
    }
}

#[cfg(test)]
mod tests;
