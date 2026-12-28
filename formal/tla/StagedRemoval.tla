--------------------------- MODULE StagedRemoval ---------------------------
(*
 * Formal TLA+ specification of `remove_worktree_staged` in `src/cmd/remove.rs`.
 *
 * Models:
 *   - Submodule guard (skip staging whenever `.gitmodules` or submodule present)
 *   - Creating a sibling staging directory
 *   - Moving top-level entries from worktree to staging dir (with possible
 *     mid-way rename failure and rollback)
 *   - Executing `git worktree remove --force` (which can succeed or fail)
 *   - Rolling back all staged entries intact on failure
 *   - Deleting staged directory in parallel on success
 *
 * Verified invariants:
 *   - FileConservationBeforeCommit: no file is lost or duplicated while
 *     the worktree is still registered
 *   - SubmoduleNeverStaged: worktrees with submodules bypass staging completely
 *   - RollbackIntact: on failure, every file is back in the worktree and no
 *     staging directory leaks
 *   - CleanRemoval: on success, worktree is unregistered and staging dir is gone
 *)

EXTENDS FiniteSets

CONSTANTS
    Files           \* e.g. {"f1", "f2", "f3"}

VARIABLES
    hasSubmodule,
    registered,
    wtFiles,        \* SUBSET Files currently in worktree dir
    stageExists,    \* BOOLEAN: sibling .waku-removing-* exists
    stageFiles,     \* SUBSET Files currently in staging dir
    pc              \* "Init" | "Staging" | "GitRemove" | "Rollback" | "CleanupStage" | "Removed" | "Failed"

vars == <<hasSubmodule, registered, wtFiles, stageExists, stageFiles, pc>>

TypeOK ==
    /\ hasSubmodule \in BOOLEAN
    /\ registered \in BOOLEAN
    /\ wtFiles \subseteq Files
    /\ stageExists \in BOOLEAN
    /\ stageFiles \subseteq Files
    /\ pc \in {"Init", "Staging", "GitRemove", "Rollback", "CleanupStage", "Removed", "Failed"}

Init ==
    /\ hasSubmodule \in BOOLEAN
    /\ registered = TRUE
    /\ wtFiles = Files
    /\ stageExists = FALSE
    /\ stageFiles = {}
    /\ pc = "Init"

\* If worktree has submodules, bypass staging and let git decide directly.
BypassStagingForSubmodule ==
    /\ pc = "Init"
    /\ hasSubmodule
    /\ pc' = "GitRemove"
    /\ UNCHANGED <<hasSubmodule, registered, wtFiles, stageExists, stageFiles>>

\* Non-submodule worktree can either skip staging (trivial tree) or create staging dir.
SkipStagingTrivial ==
    /\ pc = "Init"
    /\ ~hasSubmodule
    /\ pc' = "GitRemove"
    /\ UNCHANGED <<hasSubmodule, registered, wtFiles, stageExists, stageFiles>>

CreateStageDir ==
    /\ pc = "Init"
    /\ ~hasSubmodule
    /\ stageExists' = TRUE
    /\ pc' = "Staging"
    /\ UNCHANGED <<hasSubmodule, registered, wtFiles, stageFiles>>

\* Move one file from wtFiles to stageFiles.
StageOneFile(f) ==
    /\ pc = "Staging"
    /\ f \in wtFiles
    /\ wtFiles' = wtFiles \ {f}
    /\ stageFiles' = stageFiles \cup {f}
    /\ UNCHANGED <<hasSubmodule, registered, stageExists, pc>>

\* Rename fails mid-way during staging -> rollback staged files and fall back to GitRemove directly.
StageMoveFailsRollback ==
    /\ pc = "Staging"
    /\ wtFiles # {}
    /\ wtFiles' = wtFiles \cup stageFiles
    /\ stageFiles' = {}
    /\ stageExists' = FALSE
    /\ pc' = "GitRemove"
    /\ UNCHANGED <<hasSubmodule, registered>>

FinishStaging ==
    /\ pc = "Staging"
    /\ wtFiles = {}
    /\ pc' = "GitRemove"
    /\ UNCHANGED <<hasSubmodule, registered, wtFiles, stageExists, stageFiles>>

\* `git worktree remove --force` succeeds (cannot succeed when submodule is present).
GitRemoveSucceeds ==
    /\ pc = "GitRemove"
    /\ ~hasSubmodule
    /\ registered' = FALSE
    /\ wtFiles' = {}
    /\ pc' = IF stageExists THEN "CleanupStage" ELSE "Removed"
    /\ UNCHANGED <<hasSubmodule, stageExists, stageFiles>>

\* `git worktree remove --force` fails (locked worktree, submodule, permission error, etc.).
GitRemoveFails ==
    /\ pc = "GitRemove"
    /\ pc' = IF stageExists THEN "Rollback" ELSE "Failed"
    /\ UNCHANGED <<hasSubmodule, registered, wtFiles, stageExists, stageFiles>>

\* Rollback moves every staged file back to wt and removes empty staging dir.
RollbackOneFile(f) ==
    /\ pc = "Rollback"
    /\ f \in stageFiles
    /\ stageFiles' = stageFiles \ {f}
    /\ wtFiles' = wtFiles \cup {f}
    /\ UNCHANGED <<hasSubmodule, registered, stageExists, pc>>

FinishRollback ==
    /\ pc = "Rollback"
    /\ stageFiles = {}
    /\ stageExists' = FALSE
    /\ pc' = "Failed"
    /\ UNCHANGED <<hasSubmodule, registered, wtFiles, stageFiles>>

\* Parallel deletion of staged files after git worktree remove succeeded.
DeleteOneStagedFile(f) ==
    /\ pc = "CleanupStage"
    /\ f \in stageFiles
    /\ stageFiles' = stageFiles \ {f}
    /\ UNCHANGED <<hasSubmodule, registered, wtFiles, stageExists, pc>>

FinishCleanupStage ==
    /\ pc = "CleanupStage"
    /\ stageFiles = {}
    /\ stageExists' = FALSE
    /\ pc' = "Removed"
    /\ UNCHANGED <<hasSubmodule, registered, wtFiles, stageFiles>>

Terminal == pc \in {"Removed", "Failed"}

Next ==
    \/ BypassStagingForSubmodule
    \/ SkipStagingTrivial
    \/ CreateStageDir
    \/ \E f \in Files : StageOneFile(f)
    \/ StageMoveFailsRollback
    \/ FinishStaging
    \/ GitRemoveSucceeds
    \/ GitRemoveFails
    \/ \E f \in Files : RollbackOneFile(f)
    \/ FinishRollback
    \/ \E f \in Files : DeleteOneStagedFile(f)
    \/ FinishCleanupStage
    \/ (Terminal /\ UNCHANGED vars)

Spec ==
    /\ Init
    /\ [][Next]_vars
    /\ WF_vars(BypassStagingForSubmodule \/ SkipStagingTrivial \/ CreateStageDir)
    /\ WF_vars(FinishStaging \/ GitRemoveSucceeds \/ GitRemoveFails)
    /\ WF_vars(FinishRollback \/ FinishCleanupStage)
    /\ \A f \in Files :
        /\ WF_vars(StageOneFile(f))
        /\ WF_vars(RollbackOneFile(f))
        /\ WF_vars(DeleteOneStagedFile(f))

\* --- Safety Invariants ---

FileConservationBeforeCommit ==
    registered =>
        /\ wtFiles \cup stageFiles = Files
        /\ wtFiles \cap stageFiles = {}

SubmoduleNeverStaged ==
    hasSubmodule => ~stageExists

RollbackIntact ==
    pc = "Failed" =>
        /\ registered
        /\ wtFiles = Files
        /\ ~stageExists
        /\ stageFiles = {}

CleanRemoval ==
    pc = "Removed" =>
        /\ ~registered
        /\ ~hasSubmodule
        /\ wtFiles = {}
        /\ ~stageExists
        /\ stageFiles = {}

EventuallyTerminates == <>Terminal

=============================================================================
