/-
  Formal specification and machine-checked proofs for artifact-aware dirty
  status checking (`src/cmd/remove.rs::status_is_dirty`).
-/

namespace WakuFormal.ArtifactDirty

inductive StatusEntry where
  | malformed
  | valid (path : String)
  deriving DecidableEq, Repr

/-- Mirrors `status_is_dirty`: returns `true` iff any entry is malformed OR
    refers to a path that is NOT a configured waku artifact. -/
def isEntryDirty (isArtifact : String → Bool) : StatusEntry → Bool
  | StatusEntry.malformed => true
  | StatusEntry.valid path => !isArtifact path

def statusIsDirty (entries : List StatusEntry) (isArtifact : String → Bool) : Bool :=
  entries.any (isEntryDirty isArtifact)

/-- Fail-closed: any malformed porcelain record causes `statusIsDirty = true`,
    even if `isArtifact` accepts every path. -/
theorem fail_closed_on_malformed (entries : List StatusEntry) (isArtifact : String → Bool)
    (hMal : StatusEntry.malformed ∈ entries) :
    statusIsDirty entries isArtifact = true := by
  unfold statusIsDirty
  rw [List.any_eq_true]
  exact ⟨StatusEntry.malformed, hMal, rfl⟩

/-- Any valid entry for a non-artifact path causes `statusIsDirty = true`. -/
theorem non_artifact_change_is_dirty (entries : List StatusEntry)
    (isArtifact : String → Bool) (path : String)
    (hMem : StatusEntry.valid path ∈ entries)
    (hNotArt : isArtifact path = false) :
    statusIsDirty entries isArtifact = true := by
  unfold statusIsDirty
  rw [List.any_eq_true]
  exact ⟨StatusEntry.valid path, hMem, by simp [isEntryDirty, hNotArt]⟩

/-- If every entry is valid and matches a configured artifact, the worktree is clean. -/
theorem only_artifacts_is_clean (entries : List StatusEntry) (isArtifact : String → Bool)
    (hAll : ∀ e ∈ entries, ∃ p, e = StatusEntry.valid p ∧ isArtifact p = true) :
    statusIsDirty entries isArtifact = false := by
  unfold statusIsDirty
  rw [List.any_eq_false]
  intro e hMem
  rcases hAll e hMem with ⟨p, rfl, hArt⟩
  simp [isEntryDirty, hArt]

/-- Monotonicity: appending any status entries cannot turn a dirty worktree clean. -/
theorem dirty_monotonic_append (xs ys : List StatusEntry) (isArtifact : String → Bool)
    (hDirty : statusIsDirty xs isArtifact = true) :
    statusIsDirty (xs ++ ys) isArtifact = true := by
  unfold statusIsDirty at *
  simp [List.any_append, hDirty]

/-- Prefix boundary soundness: matching an artifact `entry` against a path `p`
    matches exact `p == entry` or strict child `p.startsWith (entry ++ "/")`,
    so sibling names like `foo-bar` are NEVER treated as artifacts of `foo`. -/
def isArtifactPath (artifacts : List String) (path : String) : Bool :=
  artifacts.any (fun a => path == a || path.startsWith (a ++ "/"))

theorem sibling_not_artifact_example :
    isArtifactPath ["node_modules"] "node_modules-backup/index.js" = false := by
  native_decide

theorem child_is_artifact_example :
    isArtifactPath ["node_modules"] "node_modules/pkg/index.js" = true := by
  native_decide

end WakuFormal.ArtifactDirty
