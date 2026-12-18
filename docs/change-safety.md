# Connectivity changes and recovery contract

Use this contract when adding or changing a command or background writer that
can interrupt access, or changing its persistence, cancellation or recovery path.
This includes reconciliation, DHCP callbacks, Wi-Fi autoconnect, supervised
process repair and startup recovery.
REST, control RPC and clients share the exhaustive `Request::policy()` in
`crates/protocol/src/request_policy.rs`. Select authorization, mutation kind,
recovery scope, pending-interface admission and request deadline there. Do not
add a transport-specific exception to the dispatcher.
Whether a writer may proceed at this moment is decided in
[`src/core/admission.rs`](../src/core/admission.rs): one `Needs` rule per kind of
writer, for requests and background work alike. Give a new background writer its
own rule and a row in that module's test table. Do not combine recovery fences,
coordinator status and pending changes at the call site.

## Admission and confirmation

| Change | Execution and persistence rule | Pending interface change |
| --- | --- | --- |
| Live interface address, role, ownership, AP/client configuration or profile activation/deactivation | Interface snapshot, tentative apply, daemon confirmation deadline, explicit commit or rollback | Generic interface edits retain per-interface ownership; convenience commands require idle interfaces |
| Live router intent, forwarding, routes or VPN chain changes | Router snapshot and any provisioning-secret journal, tentative apply, explicit commit or rollback | Router coordinator checks transaction ownership and recovery state |
| Router provisioning repair and router dataplane reconciliation | Reapply committed intent under coordinator ownership with recovery evidence; successful repair settles ownership and retires its journal without user confirmation or a new committed revision | Router coordinator checks transaction ownership and recovery state |
| Save/Forget/Reset for a missing interface | Validate revision and intent, clean up owned services, freshly prove absence, then commit durable intent | Requires idle interfaces |
| Offline router intent | Validate revision and absent dependencies, commit durable intent, then perform removal-only cleanup; report cleanup blockers without undoing saved intent | Requires idle interfaces |
| DHCP client enable/configure/disable, DHCP server configure/disable, live AP/client passphrase updates | Interface snapshot and role-specific secret journal where applicable; tentative apply, explicit commit or rollback | Requires idle interfaces |
| Standalone VPN enable/disable, connect/disconnect and Direct/VPN policy changes | Shared router coordinator, standalone tunnel/policy snapshot, atomic committed VPN intent and token | Router coordinator checks transaction ownership and recovery state |
| DHCP renew/release-and-reacquire, Wi-Fi scan/reconnect/reload and station deauthentication | Immediate operational action with subsystem ownership/recovery records | Requires idle interfaces |
| Profile library writes | Durable library edit; activation follows the live interface protocol | Requires idle interfaces |
| API/security settings | Serialized settings write; restart requirements are reported separately | Settings rules apply; no live network confirmation |
| Reads, preview and diagnostics | No runtime mutation or admission reservation | Remain available |

DHCP configuration cannot bypass confirmed interface role, ownership or
static-address transitions. The live DHCP and passphrase convenience commands use
`InterfaceTransaction` admission so convergence can run while apply awaits it.
DHCP `ReleaseDhcpClient` means release **and reacquire**, an operational lease
refresh; permanent address removal uses confirmed client disable. Rollback restores
DHCP configuration and ownership, not a promise to regain the same server lease.

Standalone VPN uses the existing router journal and confirmation endpoints.
Snapshot observation is read-only; tunnel ownership is reconstructed only under
an owned apply/recovery operation. Restoring a tunnel can change its ifindex, so
owned policy routes are rebound to the restored interface before replay. Restore
previous VPN protection before reconstructing a tunnel; a failed tunnel restore
must retain the kill switch and recovery evidence. Confirm
Direct policy before disconnecting a protected standalone tunnel. Router VPN
chains and standalone policy cannot occupy the same reserved routing namespace.
Autoconnect refresh of an already active standalone tunnel uses this coordinator
too: it cannot bypass a pending transaction, and peer/transport replacement has
a durable snapshot and compensation owner before effects. Handshake readiness
is checked before apply becomes confirmable. Repair of committed intent does not
wait for it: a silent server must leave the tunnel and kill switch in place, not
compensate them away and expose traffic on the direct uplink. Route and firewall integrity checks
use observed dataplane state, so a stale handshake alone cannot trigger a
dataplane repair.

Internet-sharing previews carry the committed revision and observed snapshot
fingerprint. TUI apply sends both expectations back; the daemon rejects a stale
preview before effects and still repeats the coordinator's snapshot check under
transaction ownership. API clients that preview should supply these expectations.

The immediate commands above are existing API behavior: they can interrupt
connectivity and do **not** promise automatic commit-confirm rollback. Treat a
new immediate command as an explicit design decision and document its recovery
proof; do not infer safety from the presence of an ownership record. Composite
network configuration belongs in an existing interface/router transaction.

Management/default-route consent authorizes a connectivity risk; it does not
commit a tentative change. A successful apply response also does not commit it.
Only the matching token persisted in committed state establishes confirmation.
A failed or disconnected response is not evidence that the operation had no
effect. The daemon owns the confirmation timer and accepted operation lifetime.

Validate configuration, ownership and required risk consent before mutation.
Revalidate applicable expected revisions, plan fingerprints and device/resource
assumptions under the mutation reservation; a preview is not an execution lease.
For offline edits, follow the cleanup and fresh absence checks in
[editing an unplugged interface](recovery.md#editing-an-unplugged-interface).
Offline router saves follow a different order described in
[saved router intent and removal-only cleanup](recovery.md#saved-router-intent-and-removal-only-cleanup).
For interface edits, failed cleanup prevents the new intent from committing;
the previous committed intent remains the compensation target. For router saves,
failed or indeterminate persistence prevents cleanup from starting. After a
successful router save, cleanup failure leaves the new intent authoritative and
is reported in `cleanup_blockers`; convergence resumes removal from that intent.

Bind confirmation and rollback to the current transaction token and scope;
stale tokens must not affect a later transaction. Only a successfully applied
transaction in its confirmable phase can admit commit. Serialize commit admission
with timeout and rollback, and check the monotonic confirmation deadline there.
An admitted commit may finish after the displayed expiry. `expires_at_unix` is
advisory: expiry schedules recovery, not a guarantee of completed restoration.
After disconnect, timeout or expiry, clients inspect current state before
retrying; they must not automatically replay a mutation.

Direct and convenience writes cannot overlap a pending interface change.
Generic interface edits and token operations use their existing scoped
transaction ownership; router operations use the router coordinator. Recovery
fences still apply before either path. Reads must remain available while a
transaction or recovery is pending.

## Runtime ownership and cancellation

All runtime writers must participate in the shared mutation gate and applicable
interface/radio locks, including background writers without a `Request`.
Separate control admission from runtime execution: interface transactions must
leave convergence workers able to run while awaiting their result. Queued work
must re-read current intent after acquiring its lane and discard stale work.
Background repair must respect transaction ownership and recovery fences.
See [the architecture](architecture.md) for the shared convergence reservation
and exclusive background execution rules.

Create the rollback-only owner and cancellation guard before runtime mutation.
Journal registration must retain its reservations until durable evidence has an
owner, including when the caller is cancelled. Interface apply transfers
compensation to an owned task that reacquires the required locks without
resetting recovery budgets. Router apply and repair instead retain their journal
and inspectable rollback-only token in `recovery_required`; caller cancellation
requires explicit rollback and does not launch background compensation. Shutdown and
restart preserve that stopped router recovery until an explicit retry.
Cancellation of an async caller does not stop a queued or running blocking
worker: storage, credential and kernel workers retain their reservations until
completion. Conflicting rollback, observation and cleanup must wait for those
effects; a late write must not outlive its recovery owner or overwrite restoration.

On shutdown, stop admission, drain accepted operations within the shutdown
budget, then cancel remaining tasks while preserving unresolved journals and
worker reservations. Client disconnection must not cancel an accepted operation.

Explicit operator cancellation is distinct from caller disconnection. The
`run_operation` envelope preserves the nested request policy; the administrative
`cancel_operation` signal does not wait for mutation admission or perform runtime
writes. The operation owner observes it before admission or during transactional
apply/repair, and completes the existing failed-apply compensation path. Cancellation
acknowledgement is not restoration proof. Confirmation, rollback and blocking
workers are not interrupted by this signal. If completion races cancellation,
clients inspect the original result and current/pending state before another write.

Explicit sharing owns policy routing for its selected exit and client return
paths, under the existing dataplane stage. Snapshot tagged rules/routes before
changes, preserve foreign VPN rules, and refresh copied gateways after prior
interfaces/DHCP have been restored. Failure of that finalization retains recovery.
Accepted sharing workers keep the nft operation reservation until writes finish.

## Durable evidence and compatibility

Use the shared [atomic-file primitives](../crates/atomic-file/src/lib.rs) for
file-based recovery evidence and committed overrides. Publication requires an
atomic replacement with file and parent-directory synchronization; newly created
private directories and their ancestors must also be durable. Journal retirement
must synchronize deletion. Preserve private permissions and reject unexpected
symlinks or object types; snapshots and secret journals can contain credentials.

Persist committed intent, its revision and matching commit token atomically.
Distinguish failure before publication, failure with proven compensation, and
an indeterminate outcome after publication. A returned I/O error alone does not
prove that old bytes survived. Never compensate using an obsolete in-memory
revision when durable commit evidence is uncertain.

Validate journal schema, scope, ownership and revision consistency before replay.
Preserve corrupt or unsupported unresolved evidence and fence the affected
scope; inability to enumerate the recovery store can block startup globally.
Independent commit proof or an exact recovery receipt may permit retirement
without replaying an unreadable journal. Do not infer that proof from corrupt
contents. Schema changes must specify supported readers and upgrade/downgrade
behavior for overrides, transaction journals, secret journals and ownership
records; see [the recovery runbook](recovery.md) and [security notes](../SECURITY.md).

## Multiple stopped journals

Only explicit router recovery can proceed alongside independent stopped
interface transactions. Under the execution reservation and coordinator lock,
validate the exact stopped records, saved snapshot, committed and attempted
intent, live router snapshot and runtime owners. Count absent DHCP servers,
forwarding endpoints, saved route bindings and selectors as dependencies.
Unknown providers, shared VPN, static routes, radio or DHCP client state,
pending credentials and damaged firewall ownership require exclusive recovery.
A cleanup fence, uncertain commit or nontransaction ownership block still wins.

No automatic worker gets this permission. Recheck the remaining fences before
restoration. An independent interface retains its own journal, stop, budget
and admission rules throughout. Only the router can settle in this operation.
A normal write must still pass ordinary admission.

## One recovery decision

Every transactional path uses the same rules, whether triggered by failed
apply, timeout, explicit rollback, cancelled work, shutdown or startup:

1. Persist the snapshot and recovery control evidence before the first mutation.
   A failed operation may already have changed runtime state.
2. Resolve independent commit proof before rollback. A network
   `commit_indeterminate` fences further writes and rollback until restart
   resolves durable evidence. A proven settings-only
   `settings_commit_indeterminate` blocks configuration persistence but keeps
   network recovery available; it must not be widened into a network rollback
   fence. New persisted fields default to full fencing unless proved settings-only.
3. Restore provisioning credentials before restarting their consumers. If this
   fails, retain the journals and do not restart consumers with staged secrets.
4. Attempt every independent restoration hook and collect all failures. Full
   router rollback uses `Stage::ALL`, traversed in reverse: dataplane, routes,
   DHCP server, output Wi-Fi, VPN chain, candidate DHCP cleanup, uplink Wi-Fi,
   interfaces, then previous DHCP clients. Candidate cleanup must precede
   interface restoration; previous DHCP clients restart afterwards.
5. Preserve snapshot, secret and control records whenever restoration is
   incomplete and attempts remain. Confirmation and overlapping mutation remain
   blocked. Apply the shared bounded recovery policy; do not reset its budget on
   a device event. When a **router** cycle stops after credentials were restored
   and the restoration hooks ran, end it as [degraded](#degraded-router-outcome).
   An **interface** stop after credentials were restored is
   [handed over to convergence](#unfinished-interface-rollback). Failed
   credentials, ownership reconstruction or storage keep the journal and its
   fence in both coordinators.
6. Retire journals only after restoration and dependent cleanup complete,
   independent commit proof makes rollback obsolete, or the degraded record
   durably holds the remaining router ownership evidence. Cleanup failure must not
   trigger a second destructive rollback of an already restored state.
   Repair of already committed router intent has a separate successful outcome:
   settle runtime ownership and retire the repair journal without entering
   `awaiting_commit`. Its failure/cancellation path still retains recovery
   ownership until compensation and cleanup are resolved.
7. Verify that a new edit can apply and commit, and that reloading committed
   storage yields its revision and intent. A cleared error alone is insufficient.

### Degraded router outcome

A stopped rollback must not become a permanent lock: a conflict or a missing
gateway often needs the very changes the lock would refuse. Committed intent did
not change during the transaction, so it is a valid target to converge to.

* Publish `router-degraded.json` before retiring the secret and transaction
  journals. Startup matches the token and finishes an interrupted hand-over
  without replaying hooks.
* The coordinator returns to `idle`. The state is reported, never used as an
  admission fence, and never described as a completed rollback.
* Keep affected interfaces in router scope and reclaim recorded VPN hops on
  startup, so applying committed or new intent stops their leftovers.
* Further failures merge into the record. The oldest interface state wins.
* Automatic repair has its own delay, from 30 seconds to 5 minutes. A missing
  link or gateway defers it before any journal or write.
* Remove the record only after a full repair verified committed intent and
  interfaces absent from that intent were restored. A commit alone is not proof.
* Baseline restoration at shutdown stays disabled while the record exists.

### Unfinished interface rollback

Convergence is the one mechanism that finishes an interface rollback. The
journal then proves ownership; it is not a lock.

* Rewrite the journal without its credentials before ending the transaction.
  They are already restored, and a restart must not replay them over a newer
  passphrase. Schema 3 is unchanged, so older daemons still recover it.
* The published restoration stays desired. Convergence retries it after 30
  seconds, doubling to 5 minutes, and retires the journal on success. Saved
  configuration then applies as usual.
* It does not count as pending work: router repair, other interfaces and new
  changes to the same interface proceed.
* A new change on the interface replaces the journal atomically and inherits
  its snapshot. The live leftover state never becomes a rollback target.
* Begin, take-over and settlement happen under the interface's runtime lane.
* Startup rebuilds this state from the journal. If restoration fails again for
  a runtime reason, the interface is handed over instead of blocked.
* Without a running converger the transaction keeps its explicit stop.

Ownership checks apply throughout: recovery must preserve foreign resources.
Successful interface rollback means restoring configuration and completing
dependent credential, service and ownership cleanup. It does not require Wi-Fi
association or a DHCP lease. During interface-transaction convergence, stop owned consumers,
restore MAC/link/address state, then restart Wi-Fi followed by DHCP with current
association readiness. This also applies when the MAC already matches the
snapshot. Never replay the snapshot MAC after a station starts: automatic mode
may have selected a fresh connection identity. Bind non-station automatic
sessions to their restored identity before allowing further previews; see the
[MAC runtime contract](architecture.md#mac-identity-sessions).
With an absent adapter, stop surviving owned tasks
and settle leases; there is no vanished link state to replay. Once cleanup
succeeds, the journal can retire and a returning adapter follows committed intent.

Restart behavior differs by coordinator: interface startup revalidates journals
and ownership in a fresh bounded recovery session, including previously stopped
attempts; stopped router recovery retains its explicit retry requirement.
A final operator cancellation is an exception to automatic interface startup
retry. Its interrupted or failed attempt requires an explicit retry. The saved
snapshot, credentials, ownership and commit proof retain the same protection.
After successful snapshot restoration, only a typed missing prerequisite in
the final derived sharing refresh can be deferred by force cancellation.
Ordinary rollback still requires that refresh.
A device event alone cannot restart a stopped cycle. During an active cycle,
repeated manual requests cannot renew its budget.
See the [operator runbook](recovery.md) for retry limits, stopped cycles,
indeterminate commits and journal cleanup failures.

## Verification required for changes to this contract

Test the production admission/coordinator paths with faults at OS or storage
boundaries. Assert runtime state where the adapter models it, durable intent,
tokens, recovery admission, journal retention/retirement, and the next successful
change. Reopening storage must be part of restart checks; reusing only an
in-memory writer cannot verify persistence.

For each changed path, cover the applicable boundaries below with production-path
regressions. Identify reused tests and explain any inapplicable rows in the change
description; the inventory of existing tests below is not the acceptance matrix.

| Boundary | Required evidence |
| --- | --- |
| Journal registration and first side effect | Failure/crash before and after publication; no mutation without owned durable recovery evidence |
| Commit publication | Failure before replacement, after publication/sync and during compensation; definite and indeterminate outcomes; reopened storage resolves token and intent together |
| Journal retirement | Failure/crash before and after deletion or receipt publication; safe retry without a second destructive rollback or deletion of a newer journal |
| Cancellation and shutdown | Cancellation during queued/running storage, credential and kernel work; reservations survive until completion, compensation has an owner and shutdown retains unresolved evidence |
| Concurrency and confirmation | Competing direct/interface/router/background writers; commit versus timeout/rollback; stale revision, fingerprint and token rejection before effects; reads remain available |
| Recovery and compatibility | Fault at each affected restoration hook, secret restoration failure, stopped budgets, repeated recovery/restart, corrupt or unsupported records, correct settings-only versus network fencing |
| Device and ownership changes | Device disappearance/reappearance or identity reuse, changed external resources, fresh offline absence checks, preservation of foreign resources and ownership evidence |

For transaction state or ordering changes, review and update the
[formal model, proofs and Rust correspondence](../formal/README.md), then run
`lake build` in `formal`. These proofs assume storage and runtime contracts;
they do not replace Rust fault and concurrency tests. Run the affected Rust
regressions and the required [CI checks](../.github/workflows/ci.yml). Changes to
kernel/network adapters also require the applicable isolated checks in
`sh packaging/test-namespaces.sh --sudo`; document unavailable checks and remaining
evidence gaps. Hardware testing remains explicitly requested work.

Current regression coverage:

| Test | Evidence |
| --- | --- |
| `standalone_vpn_is_tentative_rollback_then_commit_survives_reload` | Real VPN adapter under the router coordinator; tentative runtime, unchanged durable intent, rollback, next commit and storage reload |
| `standalone_vpn_restart_recovers_protected_policy_before_new_commit` | Reconstructed tunnel ownership and router coordinator restore a protected snapshot from the journal before accepting a new confirmed policy |
| `standalone_failed_tunnel_restore_reinstates_protection_and_retains_recovery` | Missing profile during restoration; previous protection remains, journal and commit fence survive, explicit retry and next commit succeed |
| `standalone_vpn_rollback_rebinds_owned_routes_after_tunnel_recreation` | Restored policy routes use the replacement owned tunnel index |
| `reviewed_sharing_plan_rejects_changed_revision_or_observation_before_apply` | Preview metadata rejects stale revision/fingerprint without starting a transaction; a fresh plan then commits |
| `overlapping_writes_require_idle_but_reads_and_transaction_owners_remain_available` | Shared request classification for overlapping writes, reads and scoped transaction owners |
| `lan_rollback_restores_runtime_and_storage_then_allows_a_confirmed_edit` | Control API → real reconciliation → manual/timeout rollback → address restoration and journal cleanup → next apply/commit → storage reload |
| `conflict_in_any_stage_ends_the_transaction_and_survives_restart` | Conflict in each of nine router restoration hooks → journal and secrets retired, no fence, record survives restart without replay → repair removes it → next apply/commit persisted |
| [`unfinished_rollback` tests](../src/app/tests/transaction_liveness/unfinished_rollback.rs) | Production dispatch and convergence: ended transaction blocks nothing, paced retries, take-over by a newer change, unconfigured interfaces, restart, retained storage stop |
| [`degraded` tests](../src/core/router_transaction/tests/degraded.rs) | Interrupted hand-over, failed prerequisites, repair pacing, leftover interfaces, merged failures and unreadable records |
| `every_recovery_stage_preserves_proof_across_restart_then_accepts_a_new_change` | Storage fault in each of nine router restoration hooks → all remaining hooks attempted → immutable journal and secret evidence retained → commit/apply blocked → storage reopened and stopped recovery preserved → explicit complete retry → next apply/commit persisted |
| [`transaction` tests](../src/core/transaction/tests.rs) and [regressions](../src/core/transaction/tests/regressions.rs) | Interface apply, confirmation, cancellation and recovery regressions |
| [`router_transaction` tests](../src/core/router_transaction/tests.rs) | Repair without a new revision, credential restoration ordering, commit uncertainty, cancellation and cleanup receipts |
| [`provisioning_secret_transaction` tests](../src/core/provisioning_secret_transaction/tests.rs) | Token-bound secret restoration, retained journals, schema validation and independent commit proof |
| [`recovery_control` tests](../src/core/recovery_control/tests.rs) | Bounded attempts, stopped recovery, cancellation handoff, corrupt control records and clock changes |

The router matrix checks orchestration with simulated subsystem hooks; the LAN
workflow simulates kernel I/O. They do not establish physical reachability or
real Wi-Fi association. Namespace/kernel checks and explicitly requested hardware
testing provide separate evidence. No test may equate merely returning to
`Idle` with restoration of every affected resource.

## Code examples

These excerpts use existing production types and test fixtures. Test excerpts
belong inside their linked suites; they are not standalone programs. Keep the
complete coordinator paths as the implementation reference: the excerpts show
individual obligations, not a replacement transaction implementation.

### Select admission without blocking interface convergence

In [`Request::policy()`](../crates/protocol/src/request_policy.rs), live interface
edits select `InterfaceTransaction`. The following assertions, adapted from its
policy test, express why: admission is reserved, but the dispatcher must leave
runtime execution available for the convergence worker that apply awaits.

```rust
use traffic_masq_protocol::{ControlRequest as Request, InterfaceEditRequest, InterfaceRole};

let request = Request::ApplyInterfaceEdit {
    interface: "lan0".into(),
    edit: InterfaceEditRequest {
        wifi_concurrent: false,
        randomize_mac: false,
        mac_address: None,
        cidr: "192.0.2.1/24".into(),
        role: InterfaceRole::Output,
        managed: true,
        allow_management_change: true,
    },
};
let policy = request.policy();
assert!(policy.needs_admission());
assert!(!policy.needs_execution());
assert_eq!(policy.recovery_interface, Some("lan0"));
assert!(!policy.requires_idle_interfaces); // Generic edit uses scoped ownership.
```

The last assertion does not authorize overlapping writes. The transaction manager
still checks per-interface ownership and recovery fences. Convenience interface
commands use `requires_idle_interfaces: true`. Reuse the checks in
[`dispatch_inner`](../src/api/control/dispatch.rs); a policy classification alone
does not validate consent, journal an operation or establish its recovery owner.

### Repair committed intent without asking for confirmation

The test `repair_reapplies_committed_intent_without_creating_a_revision` in the
[`router coordinator suite`](../src/core/router_transaction/tests.rs) first seeds
committed intent at revision 1. It then derives the repair target from that
persisted configuration:

```rust
let desired = RouterDesired::from_effective_config(
    &overrides
        .snapshot()
        .await
        .effective_config(&base_config())
        .expect("effective config"),
)
.expect("desired");

coordinator.repair(desired).await.expect("repair");
assert_eq!(coordinator.last_applied_revision(), Some(1));
assert_eq!(overrides.committed_revision().await, 1);
assert_eq!(coordinator.status().await, CoordinatorStatus::Idle);
let events = fake.events();
assert!(events.contains(&"apply_dataplane".to_string()));
assert!(!events.iter().any(|event| event.starts_with("rollback_")));
```

This checks that repair executes runtime work while preserving the committed
revision. Use the coordinator's repair path for this operation; a new proposed
configuration must instead use apply and explicit confirmation. The full
[`repair_inner`](../src/core/router_transaction/repair.rs) owns journal registration,
compensation, ownership settlement and retirement.

### Prove a failed rollback retains evidence and permits a later change

The [router recovery matrix](../src/core/router_transaction/tests/recovery_chain.rs)
injects a storage failure in each restoration hook, which must keep the stop. After apply has produced `token` and
the test has captured `original_journal`, its failure checks include:

```rust
fake.fail_rollback(failed_stage);
*fake.rollback_failure_kind.lock().unwrap() = Some(recovery_control::FailureKind::Storage);

assert!(coordinator.rollback_with_token(&token).await.is_err());
assert_eq!(rollback_events(&fake), RESTORATION);
assert_eq!(std::fs::read(&journal).unwrap(), original_journal);
assert!(secrets.unresolved_after_committed_cleanup(None).await.unwrap());
assert!(coordinator.commit(&token).await.is_err());
```

Checking the full event sequence proves that an independent hook failure did not
skip later restoration attempts. The complete test also rejects another apply,
reopens override storage, reconstructs the coordinator, verifies that startup
preserves the stopped cycle, and explicitly retries after removing the fault.
After successful retry it applies and commits a new candidate, then checks
durable confirmation using a freshly loaded store:

```rust
let candidate = build_candidate(&reloaded).await;
let expected_intent = candidate.desired().clone();
let plan = restarted.plan(candidate).await.unwrap();
let next_token = restarted.apply(plan).await.unwrap();
restarted.commit(&next_token).await.unwrap();
let disk = RuntimeOverrideManager::load(directory.path(), &base_config())
    .await
    .unwrap();
assert_eq!(disk.committed_revision().await, 1);
let saved = disk.snapshot().await;
let actual_intent = RouterDesired::from_effective_config(
    &saved.effective_config(&base_config()).unwrap(),
)
.unwrap();
assert_eq!(actual_intent, expected_intent);
assert_eq!(
    saved.committed_router_transaction.as_deref(),
    Some(next_token.as_str()),
);
```

For runtime-state and saved-intent assertions, also follow
`lan_rollback_restores_runtime_and_storage_then_allows_a_confirmed_edit` in the
[LAN workflow suite](../src/app/tests/transaction_liveness/failure_scenarios.rs).
It verifies restoration of the old address, removal of the candidate address,
journal retirement, and the next committed address after storage reload.

Run these focused existing regressions from the repository root:

```sh
cargo test --locked -p traffic-masq-protocol --lib interface_convergence_can_run_while_other_writers_keep_execution_reserved
cargo test --locked -p traffic-masq --lib repair_reapplies_committed_intent_without_creating_a_revision
cargo test --locked -p traffic-masq --lib every_recovery_stage_preserves_proof_across_restart_then_accepts_a_new_change
cargo test --locked -p traffic-masq --lib lan_rollback_restores_runtime_and_storage_then_allows_a_confirmed_edit
```

These commands exercise the examples' source tests. Select additional checks
from the acceptance matrix for the actual changed path.

Virtual AP cleanup failures are reported for their parent/AP scope rather than
aborting convergence of unrelated interfaces. A creation receipt can establish
ownership of a driver-assigned MAC only for the exact acknowledged wireless
object in the same kernel boot. Missing/uncertain receipt publication retains
recovery evidence and cannot authorize adoption. See the [recovery runbook](recovery.md)
for supported ownership-record readers and downgrade constraints.
