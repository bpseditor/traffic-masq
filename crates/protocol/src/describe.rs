//! Operator-facing text for error details. Clients must not print `Debug`
//! output: it leaks type names and can include whole response payloads.
use std::fmt::{Display, Formatter, Result};

use crate::{
    DhcpClientErrorDetail, RecoveryFailureKind, RouterDhcpHealthReason,
    RouterProvisioningErrorDetail, WifiClientErrorDetail, WifiClientProfileErrorDetail,
    WifiErrorDetail,
};

impl Display for DhcpClientErrorDetail {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        match self {
            Self::DhcpClientDisabled => {
                f.write_str("DHCP client support is disabled in the daemon configuration")
            }
            Self::InterfaceNotFound => f.write_str(
                "this interface is not managed by traffic-masq. Configure it as Input first",
            ),
            Self::Disabled => f.write_str("the DHCP client is disabled on this interface"),
            Self::InvalidConfig { message }
            | Self::OwnershipConflict { message }
            | Self::RuntimeFailure { message } => f.write_str(message),
            Self::PersistenceFailure { message } => {
                write!(f, "settings could not be saved: {message}")
            }
        }
    }
}

impl Display for WifiErrorDetail {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        match self {
            Self::WifiDisabled => {
                f.write_str("Wi-Fi support is disabled in the daemon configuration")
            }
            Self::InterfaceNotFound => f.write_str("Wi-Fi interface not found"),
            Self::NotWireless => f.write_str("this interface is not a Wi-Fi adapter"),
            Self::HostapdMissing => f.write_str("hostapd is not installed on the router"),
            Self::NotOwned => f.write_str("this Wi-Fi service was not started by traffic-masq"),
            Self::PassphraseMissing => f.write_str("a Wi-Fi password is required"),
            Self::CtrlTimeout => f.write_str("the Wi-Fi service did not respond in time"),
            Self::HostapdFailed { message } => write!(f, "hostapd failed: {message}"),
            Self::InvalidSpec { message } | Self::Other { message } => f.write_str(message),
        }
    }
}

impl Display for WifiClientErrorDetail {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        match self {
            Self::WifiClientDisabled => {
                f.write_str("Wi-Fi client support is disabled in the daemon configuration")
            }
            Self::InterfaceNotFound => f.write_str("Wi-Fi interface not found"),
            Self::NotWireless => f.write_str("this interface is not a Wi-Fi adapter"),
            Self::WpaSupplicantMissing => {
                f.write_str("wpa_supplicant is not installed on the router")
            }
            Self::NotOwned => f.write_str("this Wi-Fi connection was not started by traffic-masq"),
            Self::PassphraseMissing => f.write_str("a Wi-Fi password is required"),
            Self::AuthenticationFailed { reason } => {
                write!(f, "the access point refused the connection ({reason})")
            }
            Self::WpaSupplicantFailed { message } => write!(f, "wpa_supplicant failed: {message}"),
            Self::CtrlTimeout => f.write_str("the Wi-Fi service did not respond in time"),
            Self::CtrlUnavailable => f.write_str("the Wi-Fi service is not running"),
            Self::ScanBusy => f.write_str("another scan is running; try again shortly"),
            Self::ScanTimeout => f.write_str("the scan did not finish in time; try again"),
            Self::InvalidSpec { message }
            | Self::ProtocolFailure { message }
            | Self::Other { message } => f.write_str(message),
        }
    }
}

impl Display for WifiClientProfileErrorDetail {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        match self {
            Self::WifiClientDisabled => {
                f.write_str("Wi-Fi client support is disabled in the daemon configuration")
            }
            Self::ProfileNotFound => f.write_str("this Wi-Fi profile no longer exists"),
            Self::ProfileAlreadyExists => {
                f.write_str("a Wi-Fi profile with this ID already exists")
            }
            Self::ProfileActive { interfaces } => write!(
                f,
                "this profile is in use on {}; disconnect it first",
                interfaces.join(", ")
            ),
            Self::PassphraseMissing => f.write_str("a Wi-Fi password is required"),
            Self::InterfaceNotFound => f.write_str("Wi-Fi interface not found"),
            Self::PersistenceFailed { message } => {
                write!(f, "the profile could not be saved: {message}")
            }
            Self::InvalidProfile { message }
            | Self::ActivationFailed { message }
            | Self::Other { message } => f.write_str(message),
        }
    }
}

impl Display for RouterProvisioningErrorDetail {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        match self {
            Self::RouterDisabled => f.write_str("the router is not configured"),
            Self::GlobalServiceDisabled { service } => {
                write!(f, "{service} is disabled in the daemon configuration")
            }
            Self::InterfaceReused { interface } => {
                write!(f, "{interface} cannot be both the uplink and the local network")
            }
            Self::InterfaceNotFound { interface } => write!(f, "interface {interface} not found"),
            Self::RadioReused {
                phy,
                uplink,
                output,
            } => write!(f, "{uplink} and {output} share one Wi-Fi radio ({phy})"),
            Self::ManagementConfirmationRequired { interface } => write!(
                f,
                "{interface} may carry the management connection; confirm the risk first"
            ),
            Self::UplinkSecretMissing { interface } | Self::OutputSecretMissing { interface } => {
                write!(f, "a Wi-Fi password is required for {interface}")
            }
            Self::SubnetConflict {
                requested,
                conflicting,
                conflict_source,
            } => write!(
                f,
                "subnet {requested} overlaps {conflicting} ({conflict_source})"
            ),
            Self::NoAvailableSubnet => f.write_str("no free private subnet was found"),
            Self::TransactionPending => {
                f.write_str("another router change is waiting; confirm or roll it back first")
            }
            Self::RollbackRecoveryRequired => {
                f.write_str("router rollback must finish before another change")
            }
            Self::StaleCandidate {
                candidate_revision,
                current_revision,
            } => write!(
                f,
                "settings changed since this preview (revision {candidate_revision}, now {current_revision}); review again"
            ),
            Self::StalePlan => {
                f.write_str("the network changed since this preview; review again")
            }
            Self::ReadinessTimeout { detail } => write!(f, "not ready in time: {detail}"),
            Self::ApplyFailed { detail } => write!(f, "apply failed: {detail}"),
            Self::RollbackFailed { failures } => {
                write!(f, "rollback failed: {}", failures.join("; "))
            }
            Self::InvalidSecret { message }
            | Self::InvalidPool { message }
            | Self::InvalidConfiguration { message }
            | Self::Other { message } => f.write_str(message),
        }
    }
}

impl Display for RouterDhcpHealthReason {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        match self {
            Self::IntentMissing { interface } => {
                write!(f, "{interface} has no DHCP client configured")
            }
            Self::IntentMismatch { interface } => {
                write!(f, "{interface} runs different DHCP settings than saved")
            }
            Self::Waiting { interface } => write!(f, "{interface} is waiting for an address"),
            Self::Degraded { interface, detail } => write!(f, "{interface}: {detail}"),
            Self::LeaseMissing { interface } => write!(f, "{interface} has no DHCP lease"),
            Self::LeaseNotBound { interface } => {
                write!(f, "{interface} has a lease that is not active yet")
            }
            Self::LeaseExpired { interface } => write!(f, "the DHCP lease on {interface} expired"),
            Self::ObservationMismatch { interface, detail } => {
                write!(f, "{interface} does not match its lease: {detail}")
            }
        }
    }
}

impl Display for RecoveryFailureKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        f.write_str(match self {
            Self::Transient => "temporary failure",
            Self::DeviceMissing => "device missing",
            Self::Conflict => "conflict with another resource",
            Self::Incompatible => "not supported or not permitted",
            Self::Storage => "storage failure",
            Self::CommitIndeterminate => "commit outcome unknown",
            Self::Unknown => "unclassified failure",
        })
    }
}
