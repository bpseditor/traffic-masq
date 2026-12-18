namespace Transactions

/-- One transaction scope. Locking and durable I/O are abstract boundaries. -/
inductive Phase where
  | idle | registered | applying | awaitingCommit | committing
  | rollbackRequired | recoveryRequired | commitIndeterminate | degraded | settled
  deriving DecidableEq, Repr

structure State where
  phase : Phase := .idle
  journal : Bool := false
  commitProof : Bool := false
  secretsRestored : Bool := false
  runtimeRestored : Bool := false
  /-- Durable evidence for resources an ended rollback did not restore. -/
  degradedRecord : Bool := false
  /-- Committed intent was applied and verified after a degraded outcome. -/
  repaired : Bool := false
  deriving DecidableEq, Repr

def initial : State := {}

/-- Admission happens before the asynchronous persistence outcome is known.
The deadline premise describes admission, not completion time. -/
inductive Step : State → State → Prop where
  | register (s : State) (h : s.phase = .idle) :
      Step s { s with phase := .registered, journal := true }
  | apply (s : State) (h : s.phase = .registered) :
      Step s { s with phase := .applying }
  | applied (s : State) (h : s.phase = .applying) :
      Step s { s with phase := .awaitingCommit }
  | compensate (s : State)
      (h : s.phase = .registered ∨ s.phase = .applying ∨ s.phase = .awaitingCommit) :
      Step s { s with phase := .rollbackRequired }
  | admitCommit (s : State) (deadlineOpen : Bool)
      (h : s.phase = .awaitingCommit) (deadline : deadlineOpen = true) :
      Step s { s with phase := .committing }
  | commitSucceeded (s : State) (h : s.phase = .committing) :
      Step s { s with phase := .settled, commitProof := true }
  | commitFailed (s : State) (h : s.phase = .committing) :
      Step s { s with phase := .awaitingCommit }
  | commitUnknown (s : State) (h : s.phase = .committing) :
      Step s { s with phase := .commitIndeterminate }
  | restoreSecrets (s : State) (h : s.phase = .rollbackRequired) :
      Step s { s with secretsRestored := true }
  | restoreRuntime (s : State) (h : s.phase = .rollbackRequired)
      (credentials : s.secretsRestored = true) :
      Step s { s with runtimeRestored := true }
  | stopRecovery (s : State) (h : s.phase = .rollbackRequired) :
      Step s { s with phase := .recoveryRequired }
  | manualRetry (s : State) (h : s.phase = .recoveryRequired) :
      Step s { s with phase := .rollbackRequired }
  | rollbackSucceeded (s : State) (h : s.phase = .rollbackRequired)
      (restored : s.runtimeRestored = true) :
      Step s { s with phase := .settled }
  /-- Router only: hooks ran after credential restoration, but not all succeeded.
  The record is published before the journal can be retired. -/
  | degrade (s : State) (h : s.phase = .rollbackRequired)
      (credentials : s.secretsRestored = true) :
      Step s { s with phase := .degraded, degradedRecord := true }
  | repairCommitted (s : State) (h : s.phase = .degraded) :
      Step s { s with phase := .settled, degradedRecord := false, repaired := true }
  | retireJournal (s : State) (h : s.phase = .settled ∨ s.phase = .degraded) :
      Step s { s with journal := false }

/-- Finite execution prefixes, including interrupted operations. -/
inductive Reachable : State → Prop where
  | start : Reachable initial
  | next {s t : State} : Reachable s → Step s t → Reachable t

def unresolved (phase : Phase) : Prop :=
  phase ≠ .idle ∧ phase ≠ .settled ∧ phase ≠ .degraded

/-- Evidence remains until a durable commit, successful restoration, or transfer
to the degraded record, which itself remains until committed intent is verified. -/
def Safe (s : State) : Prop :=
  (unresolved s.phase → s.journal = true) ∧
  (s.runtimeRestored = true → s.secretsRestored = true) ∧
  (s.phase = .settled →
    s.commitProof = true ∨ s.runtimeRestored = true ∨ s.repaired = true) ∧
  (s.phase = .degraded → s.degradedRecord = true ∧ s.secretsRestored = true) ∧
  (s.commitProof = true → s.phase = .settled)

end Transactions
