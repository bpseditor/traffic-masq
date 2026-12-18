//! One decision: may this writer change the network now?
//!
//! Each constructor of [`Needs`] is the complete rule for one kind of writer.
//! Add a new background writer here instead of combining fences, router state
//! and pending changes at its call site. An answer is valid only while the
//! caller holds the runtime reservation it will write under.
//!
//! Resource supervisors still check their own interface fence before a write.
//! That is the last line of defence, not a second policy.
use std::path::Path;

use super::desired::DesiredNetworkState;
use super::override_manager::RuntimeOverrideManager;
use super::provisioning_secret_transaction::ProvisioningSecretTransactionStore;
use super::router_transaction::{CoordinatorStatus, RouterTransactionCoordinator};
use super::transaction::NetworkTransactionManager;

/// Which unresolved recovery refuses the writer.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Fence<'a> {
    /// The writer asks again for every interface it touches.
    PerInterface,
    /// Only a commit whose durable outcome is unknown.
    UnknownCommit,
    /// An unknown commit or a stopped router. Stopped interfaces are filtered
    /// out by the writer.
    StoppedRouter,
    /// Everything that covers this interface, or any scope when absent.
    Scope(Option<&'a str>),
    /// As `Scope`, except for the stopped journal being retried.
    Retry {
        interface: Option<&'a str>,
        journal: &'a Path,
    },
}

/// Whether staged router credentials refuse the writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Credentials {
    Ignore,
    /// An active router transaction already serializes writers and owns them.
    WhenRouterIdle,
    Always,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Needs<'a> {
    fence: Fence<'a>,
    credentials: Credentials,
    idle_interfaces: bool,
    idle_router: bool,
}

impl<'a> Needs<'a> {
    /// A control request, as classified by `Request::policy()`.
    pub(crate) fn request(
        fence: Fence<'a>,
        provisioning_recovery: bool,
        direct: bool,
        idle_interfaces: bool,
    ) -> Self {
        Self {
            fence,
            credentials: if provisioning_recovery {
                Credentials::Ignore
            } else {
                Credentials::WhenRouterIdle
            },
            idle_interfaces: direct && idle_interfaces,
            idle_router: direct,
        }
    }

    /// Desired-state convergence. Tentative changes are its own work.
    pub(crate) fn convergence() -> Self {
        Self::background(Fence::PerInterface)
    }

    /// Reaction to an association event on one interface.
    pub(crate) fn interface_event(interface: &'a str) -> Self {
        Self::background(Fence::Scope(Some(interface)))
    }

    /// Restart of supervised processes that died.
    pub(crate) fn process_liveness() -> Self {
        Self::background(Fence::StoppedRouter)
    }

    /// Repair of router routes, VPN and firewall against settled intent.
    pub(crate) fn router_audit() -> Self {
        Self {
            idle_interfaces: true,
            ..Self::background(Fence::UnknownCommit)
        }
    }

    pub(crate) fn wifi_autoconnect(interface: &'a str) -> Self {
        Self {
            credentials: Credentials::Always,
            idle_interfaces: true,
            ..Self::background(Fence::Scope(Some(interface)))
        }
    }

    /// Its requests pass request admission; this only avoids a futile attempt.
    pub(crate) fn vpn_autoconnect() -> Self {
        Self {
            idle_interfaces: true,
            ..Self::background(Fence::PerInterface)
        }
    }

    fn background(fence: Fence<'a>) -> Self {
        Self {
            fence,
            credentials: Credentials::Ignore,
            idle_interfaces: false,
            idle_router: true,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Refusal {
    #[error("{0:#}")]
    Fenced(anyhow::Error),
    #[error("router provisioning secret recovery is pending; roll back or commit the router transaction before starting another network mutation")]
    CredentialsPending,
    #[error("cannot verify router provisioning secret recovery state: {0:#}")]
    CredentialsUnknown(anyhow::Error),
    #[error("an interface transaction is pending; direct network mutations are blocked until it commits or rolls back")]
    InterfacePending,
    #[error("{}", router_refusal(*.0))]
    Router(CoordinatorStatus),
}

fn router_refusal(status: CoordinatorStatus) -> &'static str {
    match status {
        // Never refused; kept exhaustive so a new status must be classified.
        CoordinatorStatus::Idle => "router is idle",
        CoordinatorStatus::Pending => {
            "a router transaction is pending; direct network mutations are blocked until it commits or rolls back"
        }
        CoordinatorStatus::RecoveredButJournalCleanupPending => {
            "kernel state recovered; journal housekeeping is pending and will retry automatically; overlapping mutations are temporarily blocked"
        }
        CoordinatorStatus::RollbackFailed
        | CoordinatorStatus::RecoveryRequired
        | CoordinatorStatus::CommitIndeterminate => {
            "router rollback recovery is required; direct network mutations are blocked until recovery completes"
        }
    }
}

/// Where unconfirmed interface changes are visible to the caller.
pub(crate) enum InterfaceChanges<'a> {
    /// Includes stopped recovery known only from its journal.
    Transactions(&'a NetworkTransactionManager),
    Desired(&'a DesiredNetworkState),
}

pub(crate) struct WriteAdmission<'a> {
    pub(crate) root: &'a Path,
    pub(crate) overrides: &'a RuntimeOverrideManager,
    pub(crate) router: Option<&'a RouterTransactionCoordinator>,
    pub(crate) interfaces: InterfaceChanges<'a>,
}

impl<'a> WriteAdmission<'a> {
    pub(crate) fn background(
        desired: &'a DesiredNetworkState,
        router: Option<&'a RouterTransactionCoordinator>,
    ) -> Self {
        Self {
            root: desired.state_dir(),
            overrides: desired.overrides(),
            router,
            interfaces: InterfaceChanges::Desired(desired),
        }
    }

    pub(crate) async fn admit(&self, needs: Needs<'_>) -> Result<(), Refusal> {
        let recovery = self.overrides.recovery();
        match needs.fence {
            Fence::PerInterface => Ok(()),
            Fence::UnknownCommit => recovery.check_commit(self.root),
            Fence::StoppedRouter => recovery
                .check_commit(self.root)
                .and_then(|()| recovery.check_global_runtime(self.root)),
            Fence::Scope(interface) => recovery.check_scope(self.root, interface),
            Fence::Retry { interface, journal } => {
                recovery.check_rollback_scope(self.root, interface, journal)
            }
        }
        .map_err(Refusal::Fenced)?;
        self.check_credentials(needs.credentials).await?;
        if needs.idle_interfaces && self.interface_change_pending().await {
            return Err(Refusal::InterfacePending);
        }
        if needs.idle_router {
            match self.router_status().await {
                None | Some(CoordinatorStatus::Idle) => {}
                Some(status) => return Err(Refusal::Router(status)),
            }
        }
        Ok(())
    }

    async fn check_credentials(&self, credentials: Credentials) -> Result<(), Refusal> {
        let check = match credentials {
            Credentials::Ignore => false,
            Credentials::WhenRouterIdle => {
                self.router_status().await == Some(CoordinatorStatus::Idle)
            }
            Credentials::Always => true,
        };
        if !check {
            return Ok(());
        }
        let committed = self.overrides.snapshot().await.committed_router_transaction;
        match ProvisioningSecretTransactionStore::in_state_dir(
            self.root,
            self.overrides.recovery().clone(),
        )
        .unresolved_after_committed_cleanup(committed.as_deref())
        .await
        {
            Ok(false) => Ok(()),
            Ok(true) => Err(Refusal::CredentialsPending),
            Err(error) => Err(Refusal::CredentialsUnknown(error)),
        }
    }

    async fn router_status(&self) -> Option<CoordinatorStatus> {
        match self.router {
            Some(router) => Some(router.status().await),
            None => None,
        }
    }

    async fn interface_change_pending(&self) -> bool {
        match self.interfaces {
            InterfaceChanges::Transactions(transactions) => {
                !transactions.pending().await.is_empty()
            }
            InterfaceChanges::Desired(desired) => desired.has_pending().await,
        }
    }
}

#[cfg(test)]
mod tests;
