/-
  Formal specification and machine-checked proofs for `git waku clean`
  candidate classification, default selection, and upstream-gone detection.

  Corresponds to:
    - `src/cmd/clean.rs` (`initially_checked`, `is_upstream_gone`, first-parent divergence)
    - `src/cmd/clean/table.rs` (`worktree_reason`)
-/

namespace WakuFormal.CleanPolicy

inductive Reason where
  | closed
  | unchanged
  | detached
  | merged
  deriving DecidableEq, Repr

structure CandidateState where
  hasBranch : Bool
  isGone : Bool
  isUnchanged : Bool
  isDirty : Bool
  isProtected : Bool
  uniqueCommits : Option Nat
  deriving DecidableEq, Repr

/-- Mirrors `src/cmd/clean/table.rs::worktree_reason`. -/
def worktreeReason (c : CandidateState) : Reason :=
  if c.isGone then
    Reason.closed
  else if c.isUnchanged then
    Reason.unchanged
  else if !c.hasBranch then
    Reason.detached
  else
    Reason.merged

/-- Mirrors `src/cmd/clean.rs::initially_checked`. -/
def initiallyChecked (c : CandidateState) (force : Bool) : Bool :=
  !c.isProtected
    && (!c.isDirty || force)
    && !c.isUnchanged
    && (worktreeReason c == Reason.merged || c.uniqueCommits == some 0)

/-- Protected worktrees (active agent or unavailable agent check) are NEVER selected,
    even with `--force`. -/
theorem protected_never_selected (c : CandidateState) (force : Bool)
    (h : c.isProtected = true) :
    initiallyChecked c force = false := by
  simp [initiallyChecked, h]

/-- Dirty worktrees are NEVER selected unless `--force` is passed. -/
theorem dirty_requires_force (c : CandidateState)
    (h : c.isDirty = true) :
    initiallyChecked c false = false := by
  simp [initiallyChecked, h]

/-- Unchanged worktrees (no unique commits since creation on any target ref's
    first-parent line) are NEVER selected by default, even with `--force`. -/
theorem unchanged_never_selected (c : CandidateState) (force : Bool)
    (h : c.isUnchanged = true) :
    initiallyChecked c force = false := by
  simp [initiallyChecked, h]

/-- Non-merged (`closed` or `detached`) worktrees with positive or unknown unique
    commit counts are NEVER selected by default, even with `--force`. -/
theorem non_merged_with_unique_commits_never_selected
    (c : CandidateState) (force : Bool)
    (hNotMerged : worktreeReason c ≠ Reason.merged)
    (hNotZero : c.uniqueCommits ≠ some 0) :
    initiallyChecked c force = false := by
  unfold initiallyChecked
  have h1 : (worktreeReason c == Reason.merged) = false := beq_false_of_ne hNotMerged
  have h2 : (c.uniqueCommits == some 0) = false := beq_false_of_ne hNotZero
  simp [h1, h2]

/-- Exact characterization of when a worktree is selected by default. -/
theorem initially_checked_iff (c : CandidateState) (force : Bool) :
    initiallyChecked c force = true ↔
      c.isProtected = false
      ∧ (c.isDirty = false ∨ force = true)
      ∧ c.isUnchanged = false
      ∧ (worktreeReason c = Reason.merged ∨ c.uniqueCommits = some 0) := by
  simp [initiallyChecked, Bool.and_eq_true, Bool.or_eq_true, and_assoc]

/-- A closed worktree has `worktreeReason = Reason.closed`. -/
theorem gone_implies_closed (c : CandidateState) (h : c.isGone = true) :
    worktreeReason c = Reason.closed := by
  simp [worktreeReason, h]

/-- A closed worktree with positive unique commits is never selected. -/
theorem closed_with_commits_never_selected (c : CandidateState) (force : Bool) (n : Nat)
    (hGone : c.isGone = true)
    (hCommits : c.uniqueCommits = some (n + 1)) :
    initiallyChecked c force = false := by
  apply non_merged_with_unique_commits_never_selected
  · simp [worktreeReason, hGone]
  · simp [hCommits]

/-- A detached worktree (not gone, not unchanged) with unknown commit count is never selected. -/
theorem detached_unknown_commits_never_selected (c : CandidateState) (force : Bool)
    (hNoBranch : c.hasBranch = false)
    (hUnknown : c.uniqueCommits = none) :
    initiallyChecked c force = false := by
  apply non_merged_with_unique_commits_never_selected
  · unfold worktreeReason
    cases c.isGone <;> cases c.isUnchanged <;> simp [hNoBranch]
  · simp [hUnknown]

/-! ### Upstream tracking ref resolution & gone detection -/

/-- Resolve the expected tracking ref from `(remote, merge)` config entries:
    - `remote = "."` tracks local ref `merge` directly (or `refs/heads/<merge>`).
    - `remote = r` with `merge = "refs/heads/<name>"` tracks `refs/remotes/<r>/<name>`.
    - Missing `remote` or empty `remote` means no upstream is configured. -/
def expectedUpstreamRef (remote : Option String) (merge : Option String) (branch : String) :
    Option String :=
  match remote with
  | none => none
  | some r =>
    if r.isEmpty then
      none
    else if r == "." then
      match merge with
      | some m =>
        if m.isEmpty then none
        else if m.startsWith "refs/" then some m
        else some ("refs/heads/" ++ m)
      | none => none
    else
      match merge with
      | some m =>
        if m.isEmpty then
          some ("refs/remotes/" ++ r ++ "/" ++ branch)
        else if m.startsWith "refs/heads/" then
          some ("refs/remotes/" ++ r ++ "/" ++ (m.drop 11).toString)
        else if m.startsWith "refs/remotes/" then
          some m
        else
          some ("refs/remotes/" ++ r ++ "/" ++ m)
      | none =>
        some ("refs/remotes/" ++ r ++ "/" ++ branch)

/-- A branch's upstream is gone iff it has a resolved expected upstream ref that
    is absent from the repository's current refs. -/
def isUpstreamGone (remote : Option String) (merge : Option String)
    (branch : String) (existingRefs : List String) : Bool :=
  match expectedUpstreamRef remote merge branch with
  | none => false
  | some refName => !existingRefs.contains refName

/-- A local-only branch (no configured remote) is never considered gone. -/
theorem local_only_never_gone (merge : Option String) (branch : String) (refs : List String) :
    isUpstreamGone none merge branch refs = false := by
  simp [isUpstreamGone, expectedUpstreamRef]

/-- A branch created from `origin/main` (tracking `remote = "origin"`,
    `merge = "refs/heads/main"`) is NOT marked gone as long as `refs/remotes/origin/main`
    exists, even when `refs/remotes/origin/<branch>` does not exist! -/
theorem tracking_origin_main_not_gone_when_origin_main_exists
    (branch : String) (refs : List String)
    (hPresent : refs.contains "refs/remotes/origin/main" = true) :
    isUpstreamGone (some "origin") (some "refs/heads/main") branch refs = false := by
  have hExp : expectedUpstreamRef (some "origin") (some "refs/heads/main") branch =
      some "refs/remotes/origin/main" := by
    simp [expectedUpstreamRef]
    native_decide
  unfold isUpstreamGone
  rw [hExp]
  simp only [hPresent, Bool.not_true]

/-- A branch tracking a non-`origin` remote (e.g. `upstream`) is NOT marked gone
    when `refs/remotes/upstream/<branch>` exists, even if `origin` has no such ref. -/
theorem non_origin_remote_not_gone_when_present
    (refs : List String)
    (hPresent : refs.contains "refs/remotes/upstream/feat" = true) :
    isUpstreamGone (some "upstream") (some "refs/heads/feat") "feat" refs = false := by
  have hExp : expectedUpstreamRef (some "upstream") (some "refs/heads/feat") "feat" =
      some "refs/remotes/upstream/feat" := by
    simp [expectedUpstreamRef]
    native_decide
  unfold isUpstreamGone
  rw [hExp]
  simp only [hPresent, Bool.not_true]

/-- A branch tracking a local ref (`remote = "."`, `merge = "refs/heads/main"`)
    is NOT marked gone when `refs/heads/main` exists. -/
theorem local_tracking_not_gone_when_present
    (branch : String) (refs : List String)
    (hPresent : refs.contains "refs/heads/main" = true) :
    isUpstreamGone (some ".") (some "refs/heads/main") branch refs = false := by
  have hExp : expectedUpstreamRef (some ".") (some "refs/heads/main") branch =
      some "refs/heads/main" := by
    simp [expectedUpstreamRef]
  unfold isUpstreamGone
  rw [hExp]
  simp only [hPresent, Bool.not_true]

/-! ### Multi-target first-parent divergence check -/

/-- A branch tip is unchanged if it appears on the first-parent chain of ANY
    target ref in `targetFirstParents` (e.g. both `main` and `origin/main`). -/
def isUnchangedBranch (targetFirstParents : List (List String)) (tip : String) : Bool :=
  targetFirstParents.any (fun chain => chain.contains tip)

/-- A branch created at `origin/main` (on `origin/main`'s first-parent line) is
    always classified as unchanged, even when local `main` is behind `origin/main`. -/
theorem branch_at_upstream_first_parent_is_unchanged
    (mainChain upstreamChain : List String) (tip : String)
    (hOnUpstream : upstreamChain.contains tip = true) :
    isUnchangedBranch [mainChain, upstreamChain] tip = true := by
  simp only [isUnchangedBranch, List.any_cons, List.any_nil, hOnUpstream, Bool.or_true,
    Bool.or_false]

end WakuFormal.CleanPolicy
