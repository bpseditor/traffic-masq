//! What convergence needs from DHCP and Wi-Fi supervisors.
use super::*;
use crate::wifi::client::supervisor::AssociationRejection;

#[async_trait]
pub(in crate::app) trait DhcpRuntimeReconciler: Send + Sync {
    async fn spec(&self, interface: &str) -> Option<DhcpServiceSpec>;
    async fn disable(&self, interface: &str) -> Result<Option<DhcpServiceSpec>>;
    async fn binding_stale(&self, interface: &str) -> Result<bool>;
    async fn reconcile(&self, spec: DhcpServiceSpec) -> Result<()>;

    async fn ensure_runtime_alive(&self) -> Result<bool>;
}

#[async_trait]
impl DhcpRuntimeReconciler for DhcpSupervisor {
    async fn spec(&self, interface: &str) -> Option<DhcpServiceSpec> {
        self.spec(interface).await
    }

    async fn disable(&self, interface: &str) -> Result<Option<DhcpServiceSpec>> {
        self.disable(interface).await
    }

    async fn binding_stale(&self, interface: &str) -> Result<bool> {
        self.binding_stale(interface).await
    }

    async fn reconcile(&self, spec: DhcpServiceSpec) -> Result<()> {
        self.reconcile(spec).await
    }

    async fn ensure_runtime_alive(&self) -> Result<bool> {
        self.ensure_runtime_alive().await
    }
}

#[async_trait]
pub(in crate::app) trait DhcpClientRuntimeReconciler: Send + Sync {
    async fn specs(&self) -> Vec<DhcpClientSpec>;
    async fn disable(&self, interface: &str) -> Result<Option<DhcpClientSpec>>;
    async fn reconcile(&self, spec: DhcpClientSpec, link_ready: bool) -> Result<()>;
    async fn diagnostic(&self, _interface: &str) -> Option<serde_json::Value> {
        None
    }
    async fn verify_ready(&self, _interface: &str) -> Result<()> {
        Ok(())
    }
    async fn ensure_alive(&self) -> Result<bool>;
    async fn ensure_alive_for_config(&self, _config: &AppConfig) -> Result<bool> {
        self.ensure_alive().await
    }
}

#[async_trait]
impl DhcpClientRuntimeReconciler for DhcpClientSupervisor {
    async fn specs(&self) -> Vec<DhcpClientSpec> {
        self.statuses()
            .await
            .into_iter()
            .map(|status| status.spec)
            .collect()
    }

    async fn disable(&self, interface: &str) -> Result<Option<DhcpClientSpec>> {
        self.disable(interface).await
    }

    async fn reconcile(&self, spec: DhcpClientSpec, link_ready: bool) -> Result<()> {
        let name = spec.interface.clone();
        self.reconcile_with_link_ready(spec, link_ready).await;
        let status = self
            .status(&name)
            .await
            .context("DHCP client disappeared")?;
        if let crate::dhcp::client::DhcpClientRunState::Degraded { reason } = status.state {
            bail!("DHCP client on {name} is degraded: {reason}");
        }
        Ok(())
    }

    async fn diagnostic(&self, interface: &str) -> Option<serde_json::Value> {
        let status = self.status(interface).await?;
        let state = match status.state {
            crate::dhcp::client::DhcpClientRunState::Running => "running",
            crate::dhcp::client::DhcpClientRunState::WaitingForInterface => "waiting_for_interface",
            crate::dhcp::client::DhcpClientRunState::Degraded { .. } => "degraded",
        };
        Some(serde_json::json!({"state": state, "lease_present": status.lease.is_some()}))
    }

    async fn verify_ready(&self, interface: &str) -> Result<()> {
        self.wait_until_ready(interface).await
    }

    async fn ensure_alive(&self) -> Result<bool> {
        self.ensure_alive().await
    }
    async fn ensure_alive_for_config(&self, config: &AppConfig) -> Result<bool> {
        DhcpClientSupervisor::ensure_alive_for_config(self, config).await
    }
}

#[async_trait]
pub(in crate::app) trait WifiRuntimeReconciler: Send + Sync {
    async fn diagnostic(&self, _interface: &str) -> Option<serde_json::Value> {
        None
    }
    async fn ensure_alive(&self) -> Result<bool>;
    async fn ensure_alive_for_config(&self, _config: &AppConfig) -> Result<bool> {
        self.ensure_alive().await
    }

    async fn reconcile_interface(&self, _interface: &str, _config: &InterfaceConfig) -> Result<()> {
        Ok(())
    }

    async fn association_frequency(&self, _interface: &str) -> Option<u32> {
        None
    }

    async fn association_ready(&self, _interface: &str) -> Option<bool> {
        None
    }
    async fn association_ready_for_config(
        &self,
        interface: &str,
        _config: &AppConfig,
    ) -> Option<bool> {
        self.association_ready(interface).await
    }

    async fn association_rejection(&self, _interface: &str) -> Option<AssociationRejection> {
        None
    }
}

#[async_trait]
impl WifiRuntimeReconciler for HostapdSupervisor {
    async fn ensure_alive(&self) -> Result<bool> {
        Ok(HostapdSupervisor::ensure_alive(self).await?)
    }

    async fn reconcile_interface(&self, interface: &str, config: &InterfaceConfig) -> Result<()> {
        self.reconcile_interface_config(interface, config).await
    }
    async fn ensure_alive_for_config(&self, config: &AppConfig) -> Result<bool> {
        Ok(HostapdSupervisor::ensure_alive_for_config(self, config).await?)
    }
}

#[async_trait]
impl WifiRuntimeReconciler for WifiClientSupervisor {
    async fn diagnostic(&self, interface: &str) -> Option<serde_json::Value> {
        let status = self.status(interface).await?;
        Some(serde_json::json!({"pid": status.pid, "wpa_state": status.wpa_state}))
    }

    async fn association_frequency(&self, interface: &str) -> Option<u32> {
        let status = self.status(interface).await?;
        if status.wpa_state.is_connected() {
            status.freq
        } else {
            None
        }
    }
    async fn ensure_alive(&self) -> Result<bool> {
        Ok(WifiClientSupervisor::ensure_alive(self).await?)
    }

    async fn reconcile_interface(&self, interface: &str, config: &InterfaceConfig) -> Result<()> {
        self.reconcile_interface_config(interface, config).await
    }

    async fn association_ready(&self, interface: &str) -> Option<bool> {
        self.status(interface)
            .await
            .and_then(|status| status.wpa_state.association_ready())
    }

    async fn association_rejection(&self, interface: &str) -> Option<AssociationRejection> {
        WifiClientSupervisor::association_rejection(self, interface).await
    }
    async fn ensure_alive_for_config(&self, config: &AppConfig) -> Result<bool> {
        Ok(WifiClientSupervisor::ensure_alive_for_config(self, config).await?)
    }

    async fn association_ready_for_config(
        &self,
        interface: &str,
        config: &AppConfig,
    ) -> Option<bool> {
        let expected = config
            .network
            .interfaces
            .get(interface)
            .and_then(|config| {
                crate::wifi::WifiClientSpec::from_interface_config(interface, config)
                    .ok()
                    .flatten()
            })?;
        self.status(interface)
            .await
            .filter(|status| status.spec == expected)
            .and_then(|status| status.wpa_state.association_ready())
    }
}
