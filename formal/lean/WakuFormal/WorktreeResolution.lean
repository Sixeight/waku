/-
  Formal specification and machine-checked proofs for worktree path validation
  and 3-strategy worktree resolution (`src/worktree.rs`).
-/

namespace WakuFormal.WorktreeResolution

structure WorktreeEntry where
  path : String
  dirName : String
  branch : Option String
  deriving DecidableEq, Repr

inductive ResolveError where
  | notFound (query : String)
  | ambiguous (query : String) (paths : List String)
  deriving DecidableEq, Repr

/-- Mirrors safe branch-to-dirname validation in `worktree_path_with_config`:
    rejects empty strings, `.`, `..`, NUL bytes, and anything that would escape
    `worktrees_base` after replacing `/` with `-`. -/
def sanitizeWorktreeDirName (branch : String) : Option String :=
  let dirName := branch.replace "/" "-"
  if dirName.isEmpty || dirName == "." || dirName == ".." || dirName.contains '\x00' then
    none
  else
    some dirName

/-- No accepted `sanitizeWorktreeDirName` output can be empty, `.`, `..`,
    or contain NUL — guaranteeing the joined path is strictly a
    direct child of `worktrees_base`. -/
theorem sanitized_dir_name_is_safe_child (branch dirName : String)
    (h : sanitizeWorktreeDirName branch = some dirName) :
    dirName ≠ "" ∧ dirName ≠ "." ∧ dirName ≠ ".." ∧ dirName.contains '\x00' = false := by
  unfold sanitizeWorktreeDirName at h
  dsimp only at h
  split at h
  · contradiction
  · rename_i hCond
    injection h with hEq
    subst hEq
    simp only [Bool.or_eq_true, beq_iff_eq, not_or] at hCond
    rcases hCond with ⟨⟨⟨hEmpty, hDot⟩, hDotDot⟩, hNul⟩
    refine ⟨?_, hDot, hDotDot, ?_⟩
    · intro hEqEmpty
      apply hEmpty
      simp [hEqEmpty]
    · cases hN : (branch.replace "/" "-").contains '\x00'
      · rfl
      · exact absurd hN hNul

/-- Mirrors `resolve_from_list` with registered-path confinement:
    1. Exact registered path match (when `query` matches a registered worktree's path)
    2. Exact branch name match
    3. Unique directory name match (ambiguity rejected with `ResolveError.ambiguous`) -/
def resolveFromList (query : String) (worktrees : List WorktreeEntry) :
    Except ResolveError String :=
  match worktrees.find? (fun wt => wt.path == query) with
  | some wt => Except.ok wt.path
  | none =>
    match worktrees.find? (fun wt => wt.branch == some query) with
    | some wt => Except.ok wt.path
    | none =>
      let dirMatches := worktrees.filter (fun wt => wt.dirName == query)
      match dirMatches with
      | [] => Except.error (ResolveError.notFound query)
      | [one] => Except.ok one.path
      | many => Except.error (ResolveError.ambiguous query (many.map WorktreeEntry.path))

private theorem mem_of_find?_eq_some {α : Type} {p : α → Bool} {l : List α} {x : α}
    (h : l.find? p = some x) : x ∈ l := by
  induction l with
  | nil => simp at h
  | cons hd tl ih =>
    simp only [List.find?] at h
    cases hp : p hd
    · rw [hp] at h
      exact List.mem_cons_of_mem hd (ih h)
    · rw [hp] at h
      injection h with hEq
      subst hEq
      exact List.mem_cons_self ..

/-- Core security/safety invariant: `resolveFromList` ONLY ever returns a path
    belonging to the repository's registered `worktrees` list!
    Arbitrary filesystem paths like `/etc` or foreign worktrees can NEVER be returned. -/
theorem resolve_only_returns_registered (query : String) (worktrees : List WorktreeEntry)
    (path : String) (h : resolveFromList query worktrees = Except.ok path) :
    ∃ wt ∈ worktrees, wt.path = path := by
  unfold resolveFromList at h
  cases hPath : worktrees.find? (fun wt => wt.path == query) with
  | some wt =>
    rw [hPath] at h
    injection h with hEq
    exact ⟨wt, mem_of_find?_eq_some hPath, hEq⟩
  | none =>
    rw [hPath] at h
    cases hBranch : worktrees.find? (fun wt => wt.branch == some query) with
    | some wt =>
      rw [hBranch] at h
      injection h with hEq
      exact ⟨wt, mem_of_find?_eq_some hBranch, hEq⟩
    | none =>
      rw [hBranch] at h
      cases hFilter : worktrees.filter (fun wt => wt.dirName == query) with
      | nil =>
        rw [hFilter] at h
        contradiction
      | cons one rest =>
        cases rest with
        | nil =>
          rw [hFilter] at h
          injection h with hEq
          have hMem : one ∈ worktrees.filter (fun wt => wt.dirName == query) := by
            rw [hFilter]
            exact List.mem_cons_self ..
          exact ⟨one, (List.mem_filter.mp hMem).1, hEq⟩
        | cons second tail =>
          rw [hFilter] at h
          contradiction

/-- Exact branch name match takes precedence over directory name matches (even duplicate ones),
    assuming no registered path equals `query`. -/
theorem exact_branch_beats_dir_name (query : String) (worktrees : List WorktreeEntry)
    (wt : WorktreeEntry)
    (hNoPath : worktrees.find? (fun w => w.path == query) = none)
    (hBranch : worktrees.find? (fun w => w.branch == some query) = some wt) :
    resolveFromList query worktrees = Except.ok wt.path := by
  simp [resolveFromList, hNoPath, hBranch]

/-- Duplicate directory name matches (with no path or branch match) MUST be rejected
    as ambiguous rather than silently picking one worktree. -/
theorem duplicate_dir_names_rejected (query : String) (worktrees : List WorktreeEntry)
    (w1 w2 : WorktreeEntry) (rest : List WorktreeEntry)
    (hNoPath : worktrees.find? (fun w => w.path == query) = none)
    (hNoBranch : worktrees.find? (fun w => w.branch == some query) = none)
    (hDup : worktrees.filter (fun w => w.dirName == query) = w1 :: w2 :: rest) :
    resolveFromList query worktrees =
      Except.error (ResolveError.ambiguous query ((w1 :: w2 :: rest).map WorktreeEntry.path)) := by
  simp [resolveFromList, hNoPath, hNoBranch, hDup]

/-- A unique directory name match (with no path or branch match) resolves to that worktree. -/
theorem unique_dir_name_selected (query : String) (worktrees : List WorktreeEntry)
    (one : WorktreeEntry)
    (hNoPath : worktrees.find? (fun w => w.path == query) = none)
    (hNoBranch : worktrees.find? (fun w => w.branch == some query) = none)
    (hUnique : worktrees.filter (fun w => w.dirName == query) = [one]) :
    resolveFromList query worktrees = Except.ok one.path := by
  simp [resolveFromList, hNoPath, hNoBranch, hUnique]

end WakuFormal.WorktreeResolution
