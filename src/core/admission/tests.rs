use super::*;
use crate::config::{AppConfig, InterfaceConfig, InterfaceRole};
use crate::core::recovery_control::FailureKind;

struct Fixture {
    directory: tempfile::TempDir,
    desired: DesiredNetworkState,
}

impl Fixture {
    async fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let base = AppConfig::default();
        let overrides = RuntimeOverrideManager::load(directory.path(), &base)
            .await
            .unwrap();
        Self {
            directory,
            desired: DesiredNetworkState::new(base, overrides),
        }
    }

    async fn stop(&self, journal: &str) {
        let path = self.directory.path().join(journal);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{}").unwrap();
        self.desired
            .recovery()
            .stop(&path, FailureKind::Storage, "injected stop")
            .await
            .unwrap();
    }

    async fn admitted(&self, needs: Needs<'_>) -> bool {
        WriteAdmission::background(&self.desired, None)
            .admit(needs)
            .await
            .is_ok()
    }

    /// Writers in a fixed order: convergence, event on lan0, process liveness,
    /// router audit, Wi-Fi autoconnect on lan0, VPN autoconnect.
    async fn background(&self) -> [bool; 6] {
        [
            self.admitted(Needs::convergence()).await,
            self.admitted(Needs::interface_event("lan0")).await,
            self.admitted(Needs::process_liveness()).await,
            self.admitted(Needs::router_audit()).await,
            self.admitted(Needs::wifi_autoconnect("lan0")).await,
            self.admitted(Needs::vpn_autoconnect()).await,
        ]
    }

    async fn direct_request(&self, interface: Option<&str>) -> bool {
        self.admitted(Needs::request(Fence::Scope(interface), false, true, true))
            .await
    }
}

async fn propose(desired: &DesiredNetworkState, interface: &str) {
    desired
        .propose(
            "token",
            interface,
            InterfaceConfig {
                wifi_concurrent: false,
                randomize_mac: false,
                mac_address: None,
                role: InterfaceRole::Output,
                managed: false,
                ipv4: None,
                dhcp: None,
                dhcp_client: None,
                wifi: None,
                wifi_client: None,
            },
            false,
        )
        .await;
}

/// The whole background policy in one table. Change a row only together with
/// the reasoning on the corresponding `Needs` constructor.
#[tokio::test]
async fn each_unresolved_state_refuses_exactly_the_expected_background_writers() {
    let fixture = Fixture::new().await;
    assert_eq!(fixture.background().await, [true; 6], "settled");

    let fixture = Fixture::new().await;
    fixture.stop("interface-transactions/lan0.json").await;
    assert_eq!(
        fixture.background().await,
        [true, false, true, true, false, true],
        "stopped lan0"
    );

    let fixture = Fixture::new().await;
    fixture.stop("interface-transactions/lan1.json").await;
    assert_eq!(fixture.background().await, [true; 6], "stopped lan1");

    let fixture = Fixture::new().await;
    fixture.stop("router-transaction.json").await;
    assert_eq!(
        fixture.background().await,
        // The audit and autoconnect are refused by the coordinator's own
        // status, which this fixture does not have.
        [true, false, false, true, false, true],
        "stopped router journal"
    );

    let fixture = Fixture::new().await;
    fixture
        .desired
        .recovery()
        .fence_commit(fixture.directory.path(), "unknown outcome".into());
    assert_eq!(
        fixture.background().await,
        [true, false, false, false, false, true],
        "unknown commit; convergence rechecks it before any write"
    );

    let fixture = Fixture::new().await;
    propose(&fixture.desired, "lan1").await;
    assert_eq!(
        fixture.background().await,
        [true, true, true, false, false, false],
        "unconfirmed change"
    );
}

#[tokio::test]
async fn requests_are_refused_by_their_scope_and_by_unconfirmed_changes() {
    let fixture = Fixture::new().await;
    assert!(fixture.direct_request(None).await);
    fixture.stop("interface-transactions/lan0.json").await;
    assert!(!fixture.direct_request(Some("lan0")).await);
    assert!(fixture.direct_request(Some("lan1")).await);
    assert!(!fixture.direct_request(None).await, "a global scope");
    let journal = fixture
        .directory
        .path()
        .join("interface-transactions/lan0.json");
    let retry = Fence::Retry {
        interface: Some("lan0"),
        journal: &journal,
    };
    assert!(
        fixture
            .admitted(Needs::request(retry, false, true, false))
            .await,
        "a retry passes its own stop"
    );

    let fixture = Fixture::new().await;
    propose(&fixture.desired, "lan1").await;
    assert!(!fixture.direct_request(Some("lan0")).await);
    assert!(
        fixture
            .admitted(Needs::request(
                Fence::Scope(Some("lan0")),
                false,
                true,
                false
            ))
            .await,
        "transactional edits own their interface only"
    );
}

#[tokio::test]
async fn staged_router_credentials_refuse_autoconnect() {
    let fixture = Fixture::new().await;
    let secrets = ProvisioningSecretTransactionStore::in_state_dir(
        fixture.directory.path(),
        fixture.desired.recovery().clone(),
    );
    secrets
        .stage(std::collections::BTreeMap::from([(
            "lan0".to_owned(),
            (crate::wifi::store::WifiCredentialRole::Ap, None),
        )]))
        .await
        .unwrap();
    let refusal = WriteAdmission::background(&fixture.desired, None)
        .admit(Needs::wifi_autoconnect("lan0"))
        .await
        .unwrap_err();
    assert!(matches!(refusal, Refusal::CredentialsPending));
    assert!(fixture.admitted(Needs::process_liveness()).await);
}

#[test]
fn every_busy_router_status_explains_the_refusal() {
    for (status, text) in [
        (CoordinatorStatus::Pending, "router transaction is pending"),
        (
            CoordinatorStatus::RecoveredButJournalCleanupPending,
            "journal housekeeping",
        ),
        (
            CoordinatorStatus::RollbackFailed,
            "rollback recovery is required",
        ),
        (
            CoordinatorStatus::RecoveryRequired,
            "rollback recovery is required",
        ),
        (
            CoordinatorStatus::CommitIndeterminate,
            "rollback recovery is required",
        ),
    ] {
        assert!(Refusal::Router(status).to_string().contains(text));
    }
}
