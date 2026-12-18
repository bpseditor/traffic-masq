import Transactions.Model

namespace Transactions

theorem initial_safe : Safe initial := by
  simp [Safe, initial, unresolved]

theorem step_preserves_safe {s t : State} (safe : Safe s) (step : Step s t) :
    Safe t := by
  cases step
  case compensate eligible =>
    rcases eligible with h | h | h <;> simp_all [Safe, unresolved]
  case retireJournal ended =>
    rcases ended with h | h <;> simp_all [Safe, unresolved]
  all_goals simp_all [Safe, unresolved]

theorem reachable_safe {s : State} (reachable : Reachable s) : Safe s := by
  induction reachable with
  | start => exact initial_safe
  | next _ step ih => exact step_preserves_safe ih step

theorem unresolved_keeps_journal {s : State} (reachable : Reachable s)
    (pending : unresolved s.phase) : s.journal = true :=
  (reachable_safe reachable).1 pending

theorem runtime_restoration_requires_secrets {s : State} (reachable : Reachable s)
    (restored : s.runtimeRestored = true) : s.secretsRestored = true :=
  (reachable_safe reachable).2.1 restored

theorem journal_retirement_requires_outcome {s t : State}
    (reachable : Reachable s) (step : Step s t)
    (before : s.journal = true) (after : t.journal = false) :
    s.commitProof = true ∨ s.runtimeRestored = true ∨ s.repaired = true ∨
      s.degradedRecord = true := by
  have safe := reachable_safe reachable
  cases step <;> simp_all
  rename_i ended
  rcases ended with h | h
  · rcases safe.2.2.1 h with p | p | p <;> simp [p]
  · simp [(safe.2.2.2.1 h).1]

/-- A fence has no in-process outgoing transition. Restart needs durable proof
resolution and is deliberately outside this single-process model. -/
theorem indeterminate_is_fenced {s t : State}
    (fenced : s.phase = .commitIndeterminate) : ¬ Step s t := by
  intro step
  cases step <;> simp_all

theorem committed_never_restores {s t : State} (reachable : Reachable s)
    (committed : s.commitProof = true) (step : Step s t) :
    t.phase = .settled ∧ t.commitProof = true ∧
      t.runtimeRestored = s.runtimeRestored := by
  have settled := (reachable_safe reachable).2.2.2.2 committed
  cases step <;> simp_all

/-- The only exit from stopped recovery is explicit retry. -/
theorem stopped_requires_manual_retry {s t : State}
    (stopped : s.phase = .recoveryRequired) (step : Step s t) :
    t = { s with phase := .rollbackRequired } := by
  cases step <;> simp_all

/-- An incomplete rollback always leaves evidence and restored credentials. -/
theorem degraded_keeps_record {s : State} (reachable : Reachable s)
    (degraded : s.phase = .degraded) :
    s.degradedRecord = true ∧ s.secretsRestored = true :=
  (reachable_safe reachable).2.2.2.1 degraded

theorem commit_admission_requires_successful_apply {s t : State}
    (step : Step s t) (admitted : t.phase = .committing) :
    s.phase = .awaitingCommit := by
  cases step <;> simp_all

end Transactions
