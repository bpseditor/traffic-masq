//! An incomplete rollback must end the transaction, keep ownership evidence and
//! leave the router usable. OS adapters are simulated; storage is real.
use super::recovery_chain::{rollback_events, RESTORATION};
use super::*;

const CONFLICT: recovery_control::FailureKind = recovery_control::FailureKind::Conflict;

fn record_path(coordinator: &RouterTransactionCoordinator) -> std::path::PathBuf {
    coordinator
        .inner
        .journal
        .with_file_name("router-degraded.json")
}

fn saved_record(coordinator: &RouterTransactionCoordinator) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(record_path(coordinator)).unwrap()).unwrap()
}

async fn restart(
    fake: &Arc<FakeSubsystems>,
    root: &std::path::Path,
) -> (RouterTransactionCoordinator, RuntimeOverrideManager) {
    let overrides = RuntimeOverrideManager::load(root, &base_config())
        .await
        .unwrap();
    let coordinator = RouterTransactionCoordinator::new(
        RouterManager::new(fake.clone()),
        overrides.clone(),
        Duration::from_secs(60),
    );
    (coordinator, overrides)
}

async fn apply(
    coordinator: &RouterTransactionCoordinator,
    overrides: &RuntimeOverrideManager,
) -> Result<String> {
    let plan = coordinator
        .plan(build_candidate(overrides).await)
        .await
        .unwrap();
    coordinator.apply(plan).await
}

async fn committed_intent(overrides: &RuntimeOverrideManager) -> RouterDesired {
    overrides
        .build_candidate(&RouterIntentProposal::new())
        .await
        .unwrap()
        .desired()
        .clone()
}

/// Apply a change whose rollback hits a conflict in `stage`.
async fn degrade(
    coordinator: &RouterTransactionCoordinator,
    overrides: &RuntimeOverrideManager,
    fake: &FakeSubsystems,
    stage: &'static str,
) -> String {
    let token = apply(coordinator, overrides).await.unwrap();
    fake.fail_rollback(stage);
    *fake.rollback_failure_kind.lock().unwrap() = Some(CONFLICT);
    let error = coordinator.rollback_with_token(&token).await.unwrap_err();
    assert!(error.is::<RollbackDegraded>(), "{error:#}");
    token
}

#[tokio::test]
async fn conflict_in_any_stage_ends_the_transaction_and_survives_restart() {
    for stage in RESTORATION {
        let fake = FakeSubsystems::new();
        let (coordinator, overrides, directory) = coordinator_with(fake.clone()).await;
        let root = directory.path();
        let secrets = stage_test_secret(coordinator.recovery().clone(), root).await;
        *fake.rollback_secret.lock().unwrap() = Some(root.into());
        let token = apply(&coordinator, &overrides).await.unwrap();
        secrets.bind_token(&token).await.unwrap();
        fake.fail_rollback(stage);
        *fake.rollback_failure_kind.lock().unwrap() = Some(CONFLICT);

        assert!(coordinator.rollback_with_token(&token).await.is_err());
        assert_eq!(rollback_events(&fake), RESTORATION, "{stage}");
        assert_eq!(coordinator.status().await, CoordinatorStatus::Idle);
        assert!(coordinator.degraded().unwrap()[0].contains(stage));
        assert!(!coordinator.inner.journal.exists());
        assert!(!secrets
            .unresolved_after_committed_cleanup(None)
            .await
            .unwrap());
        // Neither the router nor unrelated interfaces stay fenced.
        assert!(coordinator.recovery().check_scope(root, None).is_ok());
        assert!(coordinator
            .recovery()
            .check_scope(root, Some("other0"))
            .is_ok());
        assert!(coordinator.recovery().preservation_required(root));
        // An ended token cannot act on anything later.
        assert!(coordinator.commit(&token).await.is_err());
        assert!(coordinator.rollback_with_token(&token).await.is_err());
        assert_eq!(overrides.committed_revision().await, 0);

        let (restarted, reloaded) = restart(&fake, root).await;
        let before = rollback_events(&fake);
        assert!(!restarted.recover().await.unwrap());
        assert_eq!(rollback_events(&fake), before, "hooks are not replayed");
        assert!(restarted.degraded().unwrap()[0].contains(stage));
        assert!(
            fake.retained().last().unwrap().contains(&"lan0".into()),
            "leftovers stay in router scope"
        );

        *fake.rollback_fail.lock().unwrap() = None;
        restarted
            .repair(committed_intent(&reloaded).await)
            .await
            .unwrap();
        assert!(restarted.degraded().is_none());
        assert!(!record_path(&restarted).exists());
        assert!(!restarted.recovery().preservation_required(root));
        let next = apply(&restarted, &reloaded).await.unwrap();
        restarted.commit(&next).await.unwrap();
        let (_, disk) = restart(&fake, root).await;
        assert_eq!(disk.committed_revision().await, 1);
    }
}

#[tokio::test]
async fn new_configuration_can_replace_a_degraded_one_while_the_conflict_remains() {
    let fake = FakeSubsystems::new();
    let (coordinator, overrides, _directory) = coordinator_with(fake.clone()).await;
    degrade(&coordinator, &overrides, &fake, "rollback_routes").await;

    let next = apply(&coordinator, &overrides).await.unwrap();
    assert!(coordinator.degraded().is_some());
    assert_eq!(coordinator.commit(&next).await.unwrap(), 1);
    assert!(
        coordinator.degraded().is_some(),
        "commit alone does not verify leftovers"
    );
    // Commit expedites the repair instead of waiting for the retry delay.
    coordinator
        .reconcile_dataplane(committed_intent(&overrides).await)
        .await
        .unwrap();
    assert!(coordinator.degraded().is_none());
    assert_eq!(overrides.committed_revision().await, 1);
}

#[tokio::test]
async fn failed_apply_and_operator_cancellation_also_end_degraded() {
    let fake = FakeSubsystems::new();
    let (coordinator, overrides, _directory) = coordinator_with(fake.clone()).await;
    fake.fail_apply("apply_routes");
    fake.fail_rollback("rollback_routes");
    *fake.rollback_failure_kind.lock().unwrap() = Some(CONFLICT);
    assert!(apply(&coordinator, &overrides).await.is_err());
    assert_eq!(coordinator.status().await, CoordinatorStatus::Idle);
    assert!(!coordinator.inner.journal.exists());

    *fake.apply_fail.lock().unwrap() = None;
    fake.pause_apply.store(true, Ordering::SeqCst);
    let plan = coordinator
        .plan(build_candidate(&overrides).await)
        .await
        .unwrap();
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    let worker = coordinator.clone();
    let applying = tokio::spawn(async move {
        crate::core::mutation::cancellation_scope(cancelled, worker.apply(plan)).await
    });
    fake.apply_entered.notified().await;
    cancel.send(true).unwrap();
    assert!(applying.await.unwrap().is_err());
    assert_eq!(coordinator.status().await, CoordinatorStatus::Idle);
    assert!(coordinator.degraded().is_some());
}

#[tokio::test]
async fn force_cancel_ends_a_failed_rollback_and_reports_what_remains() {
    let fake = FakeSubsystems::new();
    let (coordinator, overrides, _directory) = coordinator_with(fake.clone()).await;
    let token = apply(&coordinator, &overrides).await.unwrap();
    fake.fail_rollback("rollback_dhcp");
    assert!(coordinator.rollback().await.is_err());
    assert_eq!(
        coordinator.status().await,
        CoordinatorStatus::RollbackFailed
    );
    let outcome = coordinator.force_cancel(&token).await.unwrap();
    assert!(!outcome.sharing_deferred);
    assert!(outcome.unresolved[0].contains("rollback_dhcp"));
    assert_eq!(coordinator.status().await, CoordinatorStatus::Idle);
}

#[tokio::test]
async fn crash_before_journal_retirement_finishes_without_replaying_hooks() {
    let fake = FakeSubsystems::new();
    let (coordinator, overrides, directory) = coordinator_with(fake.clone()).await;
    let token = apply(&coordinator, &overrides).await.unwrap();
    let journal = coordinator.inner.journal.clone();
    let bytes = std::fs::read(&journal).unwrap();
    fake.fail_rollback("rollback_routes");
    *fake.rollback_failure_kind.lock().unwrap() = Some(CONFLICT);
    assert!(coordinator.rollback_with_token(&token).await.is_err());
    std::fs::write(&journal, &bytes).unwrap();

    let before = rollback_events(&fake);
    let (restarted, _) = restart(&fake, directory.path()).await;
    assert!(!restarted.recover().await.unwrap());
    assert_eq!(rollback_events(&fake), before);
    assert!(!journal.exists());
    assert_eq!(restarted.status().await, CoordinatorStatus::Idle);
    assert!(restarted.degraded().is_some());
}

#[tokio::test]
async fn failed_prerequisites_keep_the_stop_even_after_force_cancel() {
    let fake = FakeSubsystems::new();
    let (coordinator, overrides, _directory) = coordinator_with(fake.clone()).await;
    fake.fail_apply("apply_routes");
    fake.prepare_fail.store(true, Ordering::SeqCst);
    assert!(apply(&coordinator, &overrides).await.is_err());
    coordinator.inner.timer_epoch.fetch_add(1, Ordering::SeqCst);
    let token = coordinator.pending_token().await.unwrap();
    assert!(coordinator.force_cancel(&token).await.is_err());
    assert_eq!(
        coordinator.status().await,
        CoordinatorStatus::RecoveryRequired
    );
    assert!(coordinator.inner.journal.exists());
    assert!(coordinator.degraded().is_none());
    assert!(
        rollback_events(&fake).is_empty(),
        "no hook ran, so nothing is known about the runtime"
    );
}

#[tokio::test(start_paused = true)]
async fn permanent_conflict_is_repaired_at_a_bounded_pace() {
    let fake = FakeSubsystems::new();
    let (coordinator, overrides, _directory) = coordinator_with(fake.clone()).await;
    degrade(&coordinator, &overrides, &fake, "rollback_routes").await;
    let intent = committed_intent(&overrides).await;
    fake.fail_apply("apply_routes");

    for delay in [30, 60, 120, 240, 300, 300] {
        tokio::time::advance(Duration::from_secs(delay - 1)).await;
        let before = fake.events();
        assert!(coordinator
            .reconcile_dataplane(intent.clone())
            .await
            .is_err());
        assert_eq!(fake.events(), before, "no early attempt within {delay} s");
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(coordinator
            .reconcile_dataplane(intent.clone())
            .await
            .is_err());
        assert!(fake.events().len() > before.len());
        assert_eq!(coordinator.status().await, CoordinatorStatus::Idle);
    }

    // Waiting for a gateway only observes and does not spend the attempt.
    tokio::time::advance(Duration::from_secs(300)).await;
    fake.missing_gateway.store(true, Ordering::SeqCst);
    let before = fake.events().len();
    assert!(coordinator
        .reconcile_dataplane(intent.clone())
        .await
        .is_err());
    assert_eq!(&fake.events()[before..], &["health_routes"]);
    // An owned route or tunnel may itself provide the missing exit, so its
    // absence starts the repair instead of waiting for the gateway.
    fake.routes_unhealthy.store(true, Ordering::SeqCst);
    assert!(coordinator
        .reconcile_dataplane(intent.clone())
        .await
        .is_err());
    assert!(fake.events().contains(&"apply_interfaces".to_string()));
    fake.routes_unhealthy.store(false, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(300)).await;
    fake.missing_gateway.store(false, Ordering::SeqCst);
    *fake.apply_fail.lock().unwrap() = None;
    coordinator.reconcile_dataplane(intent).await.unwrap();
    assert!(coordinator.degraded().is_none());
}

#[tokio::test]
async fn repair_cleans_only_interfaces_that_saved_configuration_does_not_mention() {
    let fake = FakeSubsystems::new();
    let (coordinator, overrides, directory) = coordinator_with(fake.clone()).await;
    degrade(&coordinator, &overrides, &fake, "rollback_routes").await;
    let mut record = saved_record(&coordinator);
    record["interfaces"] = serde_json::json!([
        {"name": "lan0", "was_up": true, "ipv4_addresses": []},
        {"name": "gone0", "was_up": true, "ipv4_addresses": []}
    ]);
    std::fs::write(
        record_path(&coordinator),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    let (restarted, reloaded) = restart(&fake, directory.path()).await;
    restarted.recover().await.unwrap();
    let intent = committed_intent(&reloaded).await;

    let before = rollback_events(&fake).len();
    fake.fail_rollback("rollback_interfaces");
    assert!(restarted.repair(intent.clone()).await.is_err());
    assert!(restarted.degraded().unwrap()[0].contains("gone0"));
    assert_eq!(
        saved_record(&restarted)["unresolved"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    *fake.rollback_fail.lock().unwrap() = None;
    restarted.repair(intent).await.unwrap();
    assert_eq!(
        rollback_events(&fake)[before..],
        ["rollback_interfaces", "rollback_interfaces"],
        "one call per repair: gone0 only"
    );
    assert!(restarted.degraded().is_none());
}

#[tokio::test]
async fn repeated_failures_keep_the_oldest_interface_state() {
    let fake = FakeSubsystems::new();
    let (coordinator, overrides, directory) = coordinator_with(fake.clone()).await;
    degrade(&coordinator, &overrides, &fake, "rollback_routes").await;
    let mut record = saved_record(&coordinator);
    let original = serde_json::json!([{"name": "gone0", "was_up": true, "ipv4_addresses": []}]);
    record["interfaces"] = original.clone();
    std::fs::write(
        record_path(&coordinator),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    let (restarted, reloaded) = restart(&fake, directory.path()).await;
    restarted.recover().await.unwrap();
    let token = degrade(&restarted, &reloaded, &fake, "rollback_dhcp").await;
    let record = saved_record(&restarted);
    assert_eq!(record["interfaces"], original);
    assert_eq!(record["token"], token.as_str());
    assert!(record["unresolved"][0]
        .as_str()
        .unwrap()
        .contains("rollback_dhcp"));
}

#[tokio::test]
async fn unreadable_record_is_preserved_without_blocking_the_router() {
    let fake = FakeSubsystems::new();
    let (coordinator, overrides, directory) = coordinator_with(fake.clone()).await;
    degrade(&coordinator, &overrides, &fake, "rollback_routes").await;
    std::fs::write(record_path(&coordinator), b"{broken").unwrap();
    let (restarted, reloaded) = restart(&fake, directory.path()).await;
    restarted.recover().await.unwrap();
    assert!(restarted.degraded().unwrap()[0].contains("unreadable"));
    let kept = std::fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.to_string_lossy().ends_with(".corrupt"))
        .expect("original bytes are preserved");
    assert_eq!(std::fs::read(&kept).unwrap(), b"{broken");
    let next = apply(&restarted, &reloaded).await.unwrap();
    restarted.commit(&next).await.unwrap();
    assert!(kept.exists());
}

#[tokio::test]
async fn startup_without_a_gateway_opens_no_transaction() {
    let fake = FakeSubsystems::new();
    let (coordinator, overrides, _directory) = coordinator_with(fake.clone()).await;
    fake.missing_gateway.store(true, Ordering::SeqCst);
    let intent = committed_intent(&overrides).await;
    assert!(coordinator.repair_at_startup(intent.clone()).await.is_err());
    assert_eq!(fake.events(), ["health_routes"]);
    assert_eq!(coordinator.status().await, CoordinatorStatus::Idle);
    assert!(!coordinator.inner.journal.exists());
    assert!(coordinator.degraded().is_none());
    fake.missing_gateway.store(false, Ordering::SeqCst);
    coordinator.repair_at_startup(intent).await.unwrap();
}
