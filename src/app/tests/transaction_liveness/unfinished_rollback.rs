//! An interface rollback that cannot finish must end its transaction, block
//! nothing, and be completed by ordinary convergence. Production dispatch,
//! journals and reconciliation; only kernel I/O is simulated.
use super::*;
use crate::core::recovery::RecoveryState;
use crate::core::recovery_control::FailureKind;

const ORIGINAL: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
const CANDIDATE: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 99);
const RETRY: Duration = Duration::from_secs(30);

async fn addresses(network: &FakeNetworkProvider, name: &str) -> Vec<Ipv4Addr> {
    let mut found: Vec<_> = network
        .list_ipv4_addresses(name)
        .await
        .unwrap()
        .into_iter()
        .map(|address| address.address)
        .collect();
    found.sort();
    found
}

async fn apply_ok(fixture: &Fixture, name: &str, cidr: &str) -> String {
    match fixture.service.dispatch(apply(name, ethernet(cidr))).await {
        Response::NetworkChangePending { change } => change.token,
        other => panic!("apply on {name} must be admitted: {other:?}"),
    }
}

async fn rollback(fixture: &Fixture, token: &str) -> Response {
    fixture
        .service
        .dispatch(Request::RollbackNetworkChange {
            token: token.into(),
        })
        .await
}

fn journal(fixture: &Fixture, name: &str) -> std::path::PathBuf {
    fixture
        ._directory
        .path()
        .join(format!("interface-transactions/{name}.json"))
}

fn recovery(fixture: &Fixture) -> &RecoveryState {
    fixture.desired.recovery()
}

/// Apply a change on `name`, then refuse to undo it.
async fn release(fixture: &Fixture, name: &str, cidr: &str) {
    let token = apply_ok(fixture, name, cidr).await;
    *fixture.network.refuse_address_removal.lock().await = Some(FailureKind::Conflict);
    let response = rollback(fixture, &token).await;
    let Response::NetworkChangeReleased { change } = response else {
        panic!("an unfinished rollback must not claim restoration: {response:?}");
    };
    assert!(change.last_error.unwrap().contains("injected"));
}

async fn converge_until_restored(fixture: &Fixture, name: &str) {
    let root = fixture.desired.state_dir().to_path_buf();
    tokio::time::advance(Duration::from_secs(300)).await;
    fixture.desired.request_convergence();
    tokio::time::timeout(Duration::from_secs(60), async {
        while recovery(fixture)
            .interface_restoration(&root, name)
            .is_some()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("convergence must finish the rollback");
}

#[tokio::test(start_paused = true)]
async fn conflict_ends_the_transaction_and_convergence_finishes_it() {
    let fixture = Fixture::start(0, Duration::ZERO, 60).await;
    let root = fixture.desired.state_dir().to_path_buf();
    release(&fixture, "eth0", "192.0.2.99/24").await;

    let pending = fixture
        .service
        .dispatch(Request::PendingNetworkChanges)
        .await;
    assert!(
        matches!(&pending, Response::PendingNetworkChanges { changes } if changes.is_empty()),
        "{pending:?}"
    );
    assert!(recovery(&fixture).check_scope(&root, None).is_ok());
    assert!(recovery(&fixture).check_scope(&root, Some("eth0")).is_ok());
    assert!(
        !fixture.desired.has_pending().await,
        "router repair must not wait for this interface"
    );
    assert!(recovery(&fixture).preservation_required(&root));
    assert!(journal(&fixture, "eth0").exists());
    let Response::Interfaces { interfaces } =
        fixture.service.dispatch(Request::ListInterfaces).await
    else {
        panic!("interfaces must stay readable")
    };
    let eth0 = interfaces
        .iter()
        .find(|status| status.interface.name == "eth0")
        .unwrap();
    assert!(eth0.restoring.as_ref().unwrap().contains("injected"));

    // Another interface can be changed and confirmed meanwhile.
    *fixture.network.refuse_address_removal.lock().await = None;
    let other = apply_ok(&fixture, "wlan0", "198.51.100.1/24").await;
    let committed = fixture
        .service
        .dispatch(Request::CommitNetworkChange { token: other })
        .await;
    assert!(
        matches!(committed, Response::NetworkChangeCommitted { .. }),
        "{committed:?}"
    );

    converge_until_restored(&fixture, "eth0").await;
    assert_eq!(addresses(&fixture.network, "eth0").await, [ORIGINAL]);
    assert!(!journal(&fixture, "eth0").exists());
    assert!(!recovery(&fixture).preservation_required(&root));
    assert!(!fixture.desired.has_pending().await);
}

#[tokio::test(start_paused = true)]
async fn repeated_failures_are_paced() {
    let fixture = Fixture::start(0, Duration::ZERO, 60).await;
    let root = fixture.desired.state_dir().to_path_buf();
    release(&fixture, "eth0", "192.0.2.99/24").await;
    let wait = || {
        recovery(&fixture)
            .interface_restoration(&root, "eth0")
            .unwrap()
            .wait()
    };
    assert!(wait() <= RETRY && wait() > RETRY / 2);
    fixture.desired.request_convergence();
    let pass = fixture
        .desired
        .pass_covering(fixture.desired.version())
        .await;
    assert!(
        pass.failures["eth0"].contains("next attempt"),
        "{:?}",
        pass.failures
    );
    assert!(wait() <= RETRY, "an early pass must not extend the delay");

    tokio::time::advance(RETRY).await;
    fixture.desired.request_convergence();
    let pass = fixture
        .desired
        .pass_covering(fixture.desired.version())
        .await;
    assert!(pass.failures["eth0"].contains("injected"));
    assert!(
        wait() > RETRY,
        "a failed attempt doubles the delay: {:?}",
        wait()
    );
}

#[tokio::test(start_paused = true)]
async fn newer_change_takes_over_the_original_snapshot() {
    let fixture = Fixture::start(0, Duration::ZERO, 60).await;
    let root = fixture.desired.state_dir().to_path_buf();
    release(&fixture, "eth0", "192.0.2.99/24").await;
    *fixture.network.refuse_address_removal.lock().await = None;

    let token = apply_ok(&fixture, "eth0", "192.0.2.50/24").await;
    assert!(recovery(&fixture)
        .interface_restoration(&root, "eth0")
        .is_none());
    assert!(fixture.desired.has_pending().await);
    assert_eq!(
        addresses(&fixture.network, "eth0").await,
        [Ipv4Addr::new(192, 0, 2, 50)]
    );
    let response = rollback(&fixture, &token).await;
    assert!(
        matches!(response, Response::NetworkChangeRolledBack { .. }),
        "{response:?}"
    );
    assert_eq!(
        addresses(&fixture.network, "eth0").await,
        [ORIGINAL],
        "not the leftover of the failed change"
    );
    assert!(!journal(&fixture, "eth0").exists());
}

#[tokio::test(start_paused = true)]
async fn interface_without_saved_configuration_is_still_cleaned_up() {
    let fixture = Fixture::start(0, Duration::ZERO, 60).await;
    fixture.network.add_interface("usb0", 9).await;
    release(&fixture, "usb0", "203.0.113.1/24").await;
    *fixture.network.refuse_address_removal.lock().await = None;
    converge_until_restored(&fixture, "usb0").await;
    assert!(addresses(&fixture.network, "usb0").await.is_empty());
    assert!(!fixture
        .desired
        .effective()
        .await
        .unwrap()
        .network
        .interfaces
        .contains_key("usb0"));
}

#[tokio::test(start_paused = true)]
async fn restart_keeps_restoring_without_blocking_the_interface() {
    let mut fixture = Fixture::start(0, Duration::ZERO, 60).await;
    let root = fixture.desired.state_dir().to_path_buf();
    let base = fixture.desired.committed_config().await.unwrap();
    release(&fixture, "eth0", "192.0.2.99/24").await;
    fixture.worker.take().unwrap().abort();

    // The conflict is still there when the daemon comes back.
    let session = RecoveryState::default();
    let interfaces = crate::core::interface::InterfaceManager::new(
        fixture.network.clone(),
        fixture.ownership.clone(),
    );
    let overrides = RuntimeOverrideManager::load_with_recovery(session.clone(), &root, &base)
        .await
        .unwrap();
    crate::core::transaction::recover_interface_transactions(
        &session,
        &root,
        &interfaces,
        &overrides.snapshot().await,
        &crate::wifi::WifiRuntimeDirs::new(root.join("ap"), root.join("sta")),
    )
    .await
    .unwrap();
    assert!(session.check_scope(&root, Some("eth0")).is_ok());
    assert!(session.interface_restoration(&root, "eth0").is_some());
    assert!(journal(&fixture, "eth0").exists());

    *fixture.network.refuse_address_removal.lock().await = None;
    tokio::time::advance(RETRY).await;
    let desired = DesiredNetworkState::new(base, overrides);
    let failures = reconcile_network_runtime_once(
        &desired,
        &fixture.ownership,
        fixture.network.clone(),
        &FakeDhcpReconciler::default(),
        None::<&FakeWifiReconciler>,
        Some(fixture.wifi.as_ref()),
        Some(&FakeDhcpClientReconciler::default()),
    )
    .await
    .unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert!(session.interface_restoration(&root, "eth0").is_none());
    assert_eq!(addresses(&fixture.network, "eth0").await, [ORIGINAL]);
    assert!(!journal(&fixture, "eth0").exists());
}

#[tokio::test(start_paused = true)]
async fn suspect_storage_still_requires_an_explicit_retry() {
    let fixture = Fixture::start(0, Duration::ZERO, 60).await;
    let root = fixture.desired.state_dir().to_path_buf();
    let token = apply_ok(&fixture, "eth0", "192.0.2.99/24").await;
    *fixture.network.refuse_address_removal.lock().await = Some(FailureKind::Storage);
    assert!(matches!(
        rollback(&fixture, &token).await,
        Response::Error { .. }
    ));
    assert!(recovery(&fixture).check_scope(&root, Some("eth0")).is_err());
    assert!(recovery(&fixture)
        .interface_restoration(&root, "eth0")
        .is_none());
    assert!(addresses(&fixture.network, "eth0")
        .await
        .contains(&CANDIDATE));
    *fixture.network.refuse_address_removal.lock().await = None;
    assert!(matches!(
        rollback(&fixture, &token).await,
        Response::NetworkChangeRolledBack { .. }
    ));
    assert_eq!(addresses(&fixture.network, "eth0").await, [ORIGINAL]);
}
