//! Observed interface data returned by the control API.

use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkInterfaceView {
    pub index: u32,
    pub name: String,
    /// Administrative state. Use [`Self::link_state`] to describe the link.
    pub is_up: bool,
    /// Lower-layer state; absent when unknown or reported by an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carrier: Option<bool>,
    #[serde(default)]
    pub rx_bytes: u64,
    #[serde(default)]
    pub tx_bytes: u64,
    #[serde(default)]
    pub is_wireless: bool,
}

/// What an operator should be told about a present interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    Up,
    /// Enabled, but nothing is connected on the other side.
    NoCarrier,
    Down,
}

impl LinkState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::NoCarrier => "no link",
            Self::Down => "down",
        }
    }
}

impl NetworkInterfaceView {
    pub fn link_state(&self) -> LinkState {
        match (self.is_up, self.carrier) {
            (false, _) => LinkState::Down,
            (true, Some(false)) => LinkState::NoCarrier,
            (true, _) => LinkState::Up,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ipv4AddressInfoView {
    pub interface_index: u32,
    pub address: Ipv4Addr,
    pub prefix_len: u8,
    #[serde(default)]
    pub protocol: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressOwnerView {
    TrafficMasqStatic,
    TrafficMasqDhcp,
    Untagged,
    Foreign(u8),
}

impl AddressOwnerView {
    pub fn from_protocol(protocol: Option<u8>) -> Self {
        match protocol {
            None | Some(0) => Self::Untagged,
            Some(201) => Self::TrafficMasqStatic,
            Some(202) => Self::TrafficMasqDhcp,
            Some(other) => Self::Foreign(other),
        }
    }
}

impl Ipv4AddressInfoView {
    pub fn owner(&self) -> AddressOwnerView {
        AddressOwnerView::from_protocol(self.protocol)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceStatusView {
    #[serde(default)]
    pub owned_ipv4_addresses: Option<Vec<Ipv4AddressInfoView>>,
    pub interface: NetworkInterfaceView,
    pub ipv4_addresses: Vec<Ipv4AddressInfoView>,
    #[serde(default)]
    pub has_default_route: bool,
    /// Why an ended rollback is still being finished in the background.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restoring: Option<String>,
}
