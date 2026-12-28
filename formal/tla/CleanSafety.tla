--------------------------- MODULE CleanSafety ---------------------------
(*
 * Formal TLA+ specification of the `git waku clean` safety protocol.
 *
 * Models the multi-step sequence:
 *   1. Listing snapshot (head, branch, dirty, active-agent check)
 *   2. User selection (protected worktrees cannot be selected)
 *   3. Sequential per-worktree pre-removal verification + removal
 *      (re-check active agent, verify registered HEAD & branch match snapshot,
 *       verify still clean if !allowDirty)
 *   4. Branch deletion with expected-OID verification (prevents TOCTOU loss
 *      when another process advances a branch ref after worktree removal)
 *
 * Concurrent external actors can edit files, commit, switch branches,
 * start/stop AI agents, unregister/recreate directories, or move branch refs
 * at any step between listing, worktree removal, and branch deletion.
 *)

EXTENDS Naturals, FiniteSets

CONSTANTS
    Worktrees,      \* e.g. {"w1", "w2"}
    Branches,       \* e.g. {"b1", "b2"}
    MaxCommit       \* e.g. 3

Commits == 1..MaxCommit
BranchStates == Branches \cup {"detached"}

VARIABLES
    \* Repository / filesystem state
    registered,     \* [Worktrees -> BOOLEAN]
    dirExists,      \* [Worktrees -> BOOLEAN]
    wtBranch,       \* [Worktrees -> BranchStates]
    wtHead,         \* [Worktrees -> Commits]
    wtDirty,        \* [Worktrees -> BOOLEAN]
    agentActive,    \* [Worktrees -> BOOLEAN]
    branchRef,      \* [Branches -> 0..MaxCommit] (0 = deleted)

    \* Clean command state
    phase,          \* "Idle" | "Listed" | "Removing" | "DeletingBranches" | "Done"
    forceFlag,      \* BOOLEAN
    snapHead,       \* [Worktrees -> Commits]
    snapBranch,     \* [Worktrees -> BranchStates]
    snapDirty,      \* [Worktrees -> BOOLEAN]
    snapProtected,  \* [Worktrees -> BOOLEAN]
    pendingRemove,  \* SUBSET Worktrees
    removedBranches,\* SUBSET (Branches \X Commits)

    \* History variables for safety invariants
    deletedWtWithAgent,
    deletedUnseenDirtyWt,
    deletedChangedWt,
    deletedUnregisteredDir,
    deletedMovedBranch

vars == <<
    registered, dirExists, wtBranch, wtHead, wtDirty, agentActive, branchRef,
    phase, forceFlag, snapHead, snapBranch, snapDirty, snapProtected,
    pendingRemove, removedBranches,
    deletedWtWithAgent, deletedUnseenDirtyWt, deletedChangedWt,
    deletedUnregisteredDir, deletedMovedBranch
>>

TypeOK ==
    /\ registered \in [Worktrees -> BOOLEAN]
    /\ dirExists \in [Worktrees -> BOOLEAN]
    /\ wtBranch \in [Worktrees -> BranchStates]
    /\ wtHead \in [Worktrees -> Commits]
    /\ wtDirty \in [Worktrees -> BOOLEAN]
    /\ agentActive \in [Worktrees -> BOOLEAN]
    /\ branchRef \in [Branches -> 0..MaxCommit]
    /\ phase \in {"Idle", "Listed", "Removing", "DeletingBranches", "Done"}
    /\ forceFlag \in BOOLEAN
    /\ snapHead \in [Worktrees -> Commits]
    /\ snapBranch \in [Worktrees -> BranchStates]
    /\ snapDirty \in [Worktrees -> BOOLEAN]
    /\ snapProtected \in [Worktrees -> BOOLEAN]
    /\ pendingRemove \subseteq Worktrees
    /\ removedBranches \subseteq (Branches \X Commits)
    /\ deletedWtWithAgent \in BOOLEAN
    /\ deletedUnseenDirtyWt \in BOOLEAN
    /\ deletedChangedWt \in BOOLEAN
    /\ deletedUnregisteredDir \in BOOLEAN
    /\ deletedMovedBranch \in BOOLEAN

Init ==
    /\ registered = [w \in Worktrees |-> TRUE]
    /\ dirExists = [w \in Worktrees |-> TRUE]
    /\ wtBranch \in [Worktrees -> BranchStates]
    \* Git invariant: two registered worktrees cannot check out the same branch
    /\ \A w1, w2 \in Worktrees :
        (w1 # w2 /\ wtBranch[w1] # "detached") => wtBranch[w1] # wtBranch[w2]
    /\ wtHead = [w \in Worktrees |-> 1]
    /\ wtDirty \in [Worktrees -> BOOLEAN]
    /\ agentActive \in [Worktrees -> BOOLEAN]
    /\ branchRef = [b \in Branches |-> 1]
    /\ phase = "Idle"
    /\ forceFlag \in BOOLEAN
    /\ snapHead = [w \in Worktrees |-> 1]
    /\ snapBranch = wtBranch
    /\ snapDirty = wtDirty
    /\ snapProtected = agentActive
    /\ pendingRemove = {}
    /\ removedBranches = {}
    /\ deletedWtWithAgent = FALSE
    /\ deletedUnseenDirtyWt = FALSE
    /\ deletedChangedWt = FALSE
    /\ deletedUnregisteredDir = FALSE
    /\ deletedMovedBranch = FALSE

\* Step 1: Take listing snapshot of worktrees and active agents.
TakeSnapshot ==
    /\ phase = "Idle"
    /\ phase' = "Listed"
    /\ snapHead' = wtHead
    /\ snapBranch' = wtBranch
    /\ snapDirty' = wtDirty
    /\ snapProtected' = agentActive
    /\ UNCHANGED <<
        registered, dirExists, wtBranch, wtHead, wtDirty, agentActive, branchRef,
        forceFlag, pendingRemove, removedBranches,
        deletedWtWithAgent, deletedUnseenDirtyWt, deletedChangedWt,
        deletedUnregisteredDir, deletedMovedBranch
       >>

\* Step 2: Select a subset of non-protected worktrees.
\* (Models both --yes default selection and interactive selection.)
SelectWorktrees ==
    /\ phase = "Listed"
    /\ \E chosen \in SUBSET Worktrees :
        /\ \A w \in chosen : ~snapProtected[w]
        /\ pendingRemove' = chosen
    /\ phase' = "Removing"
    /\ UNCHANGED <<
        registered, dirExists, wtBranch, wtHead, wtDirty, agentActive, branchRef,
        forceFlag, snapHead, snapBranch, snapDirty, snapProtected, removedBranches,
        deletedWtWithAgent, deletedUnseenDirtyWt, deletedChangedWt,
        deletedUnregisteredDir, deletedMovedBranch
       >>

\* Step 3: Verify safety checks and remove one selected worktree.
\* Models atomic check+remove (the OS-level TOCTOU window during git exec is
\* outside userspace, so we verify the protocol-level checks before removal).
RemoveOneWorktree(w) ==
    /\ phase = "Removing"
    /\ w \in pendingRemove
    /\ LET allowDirty == forceFlag \/ snapDirty[w]
           safe ==
               /\ ~agentActive[w]
               /\ registered[w]
               /\ dirExists[w]
               /\ wtHead[w] = snapHead[w]
               /\ wtBranch[w] = snapBranch[w]
               /\ (allowDirty \/ ~wtDirty[w])
       IN
       IF safe THEN
           /\ registered' = [registered EXCEPT ![w] = FALSE]
           /\ dirExists' = [dirExists EXCEPT ![w] = FALSE]
           /\ pendingRemove' = pendingRemove \ {w}
           /\ removedBranches' =
                IF snapBranch[w] \in Branches
                THEN removedBranches \cup {<<snapBranch[w], snapHead[w]>>}
                ELSE removedBranches
           \* Record any invariant violation (must stay FALSE!)
           /\ deletedWtWithAgent' = (deletedWtWithAgent \/ agentActive[w])
           /\ deletedUnseenDirtyWt' = (deletedUnseenDirtyWt \/ (~allowDirty /\ wtDirty[w]))
           /\ deletedChangedWt' =
                (deletedChangedWt \/ wtHead[w] # snapHead[w] \/ wtBranch[w] # snapBranch[w])
           /\ deletedUnregisteredDir' = (deletedUnregisteredDir \/ ~registered[w])
           /\ UNCHANGED <<
                wtBranch, wtHead, wtDirty, agentActive, branchRef,
                phase, forceFlag, snapHead, snapBranch, snapDirty, snapProtected,
                deletedMovedBranch
              >>
       ELSE
           \* Safety check rejected removal; leave worktree and branch intact.
           /\ pendingRemove' = pendingRemove \ {w}
           /\ UNCHANGED <<
                registered, dirExists, wtBranch, wtHead, wtDirty, agentActive, branchRef,
                phase, forceFlag, snapHead, snapBranch, snapDirty, snapProtected,
                removedBranches,
                deletedWtWithAgent, deletedUnseenDirtyWt, deletedChangedWt,
                deletedUnregisteredDir, deletedMovedBranch
              >>

FinishRemovals ==
    /\ phase = "Removing"
    /\ pendingRemove = {}
    /\ phase' = "DeletingBranches"
    /\ UNCHANGED <<
        registered, dirExists, wtBranch, wtHead, wtDirty, agentActive, branchRef,
        forceFlag, snapHead, snapBranch, snapDirty, snapProtected,
        pendingRemove, removedBranches,
        deletedWtWithAgent, deletedUnseenDirtyWt, deletedChangedWt,
        deletedUnregisteredDir, deletedMovedBranch
       >>

\* Step 4: Delete each branch whose worktree was removed, ONLY if its ref
\* still points to the expected snapshot OID (prevents losing a concurrent
\* commit/ref update between worktree removal and branch deletion).
DeleteOneBranch(entry) ==
    /\ phase = "DeletingBranches"
    /\ entry \in removedBranches
    /\ LET b == entry[1]
           expectedOid == entry[2]
       IN
       IF branchRef[b] = expectedOid THEN
           /\ branchRef' = [branchRef EXCEPT ![b] = 0]
           /\ removedBranches' = removedBranches \ {entry}
           /\ deletedMovedBranch' = (deletedMovedBranch \/ branchRef[b] # expectedOid)
           /\ UNCHANGED <<
                registered, dirExists, wtBranch, wtHead, wtDirty, agentActive,
                phase, forceFlag, snapHead, snapBranch, snapDirty, snapProtected,
                pendingRemove,
                deletedWtWithAgent, deletedUnseenDirtyWt, deletedChangedWt,
                deletedUnregisteredDir
              >>
       ELSE
           \* Ref moved (or already deleted): do NOT force-delete the new tip!
           /\ removedBranches' = removedBranches \ {entry}
           /\ UNCHANGED <<
                registered, dirExists, wtBranch, wtHead, wtDirty, agentActive, branchRef,
                phase, forceFlag, snapHead, snapBranch, snapDirty, snapProtected,
                pendingRemove,
                deletedWtWithAgent, deletedUnseenDirtyWt, deletedChangedWt,
                deletedUnregisteredDir, deletedMovedBranch
              >>

FinishClean ==
    /\ phase = "DeletingBranches"
    /\ removedBranches = {}
    /\ phase' = "Done"
    /\ UNCHANGED <<
        registered, dirExists, wtBranch, wtHead, wtDirty, agentActive, branchRef,
        forceFlag, snapHead, snapBranch, snapDirty, snapProtected,
        pendingRemove, removedBranches,
        deletedWtWithAgent, deletedUnseenDirtyWt, deletedChangedWt,
        deletedUnregisteredDir, deletedMovedBranch
       >>

\* --- Concurrent external actor actions ---

ExternalEdit(w) ==
    /\ phase \in {"Listed", "Removing"}
    /\ dirExists[w]
    /\ ~wtDirty[w]
    /\ wtDirty' = [wtDirty EXCEPT ![w] = TRUE]
    /\ UNCHANGED <<
        registered, dirExists, wtBranch, wtHead, agentActive, branchRef,
        phase, forceFlag, snapHead, snapBranch, snapDirty, snapProtected,
        pendingRemove, removedBranches,
        deletedWtWithAgent, deletedUnseenDirtyWt, deletedChangedWt,
        deletedUnregisteredDir, deletedMovedBranch
       >>

ExternalCommit(w) ==
    /\ phase \in {"Listed", "Removing"}
    /\ registered[w]
    /\ wtHead[w] < MaxCommit
    /\ LET nextCommit == wtHead[w] + 1
       IN
       /\ wtHead' = [wtHead EXCEPT ![w] = nextCommit]
       /\ branchRef' =
            IF wtBranch[w] \in Branches
            THEN [branchRef EXCEPT ![wtBranch[w]] = nextCommit]
            ELSE branchRef
    /\ UNCHANGED <<
        registered, dirExists, wtBranch, wtDirty, agentActive,
        phase, forceFlag, snapHead, snapBranch, snapDirty, snapProtected,
        pendingRemove, removedBranches,
        deletedWtWithAgent, deletedUnseenDirtyWt, deletedChangedWt,
        deletedUnregisteredDir, deletedMovedBranch
       >>

ExternalSwitchBranch(w) ==
    /\ phase \in {"Listed", "Removing"}
    /\ registered[w]
    /\ wtBranch[w] # "detached"
    /\ wtBranch' = [wtBranch EXCEPT ![w] = "detached"]
    /\ UNCHANGED <<
        registered, dirExists, wtHead, wtDirty, agentActive, branchRef,
        phase, forceFlag, snapHead, snapBranch, snapDirty, snapProtected,
        pendingRemove, removedBranches,
        deletedWtWithAgent, deletedUnseenDirtyWt, deletedChangedWt,
        deletedUnregisteredDir, deletedMovedBranch
       >>

ExternalAgentStart(w) ==
    /\ phase \in {"Listed", "Removing"}
    /\ dirExists[w]
    /\ ~agentActive[w]
    /\ agentActive' = [agentActive EXCEPT ![w] = TRUE]
    /\ UNCHANGED <<
        registered, dirExists, wtBranch, wtHead, wtDirty, branchRef,
        phase, forceFlag, snapHead, snapBranch, snapDirty, snapProtected,
        pendingRemove, removedBranches,
        deletedWtWithAgent, deletedUnseenDirtyWt, deletedChangedWt,
        deletedUnregisteredDir, deletedMovedBranch
       >>

ExternalUnregisterRecreate(w) ==
    /\ phase \in {"Listed", "Removing"}
    /\ registered[w]
    /\ registered' = [registered EXCEPT ![w] = FALSE]
    /\ dirExists' = [dirExists EXCEPT ![w] = TRUE]
    /\ UNCHANGED <<
        wtBranch, wtHead, wtDirty, agentActive, branchRef,
        phase, forceFlag, snapHead, snapBranch, snapDirty, snapProtected,
        pendingRemove, removedBranches,
        deletedWtWithAgent, deletedUnseenDirtyWt, deletedChangedWt,
        deletedUnregisteredDir, deletedMovedBranch
       >>

\* Another process updates a branch ref (e.g. git fetch / git branch -f) after
\* its worktree has been removed, before clean runs delete_branches.
ExternalBranchAdvance(b) ==
    /\ phase \in {"Removing", "DeletingBranches"}
    /\ branchRef[b] > 0
    /\ branchRef[b] < MaxCommit
    /\ \A w \in Worktrees : registered[w] => wtBranch[w] # b
    /\ branchRef' = [branchRef EXCEPT ![b] = branchRef[b] + 1]
    /\ UNCHANGED <<
        registered, dirExists, wtBranch, wtHead, wtDirty, agentActive,
        phase, forceFlag, snapHead, snapBranch, snapDirty, snapProtected,
        pendingRemove, removedBranches,
        deletedWtWithAgent, deletedUnseenDirtyWt, deletedChangedWt,
        deletedUnregisteredDir, deletedMovedBranch
       >>

Next ==
    \/ TakeSnapshot
    \/ SelectWorktrees
    \/ \E w \in Worktrees : RemoveOneWorktree(w)
    \/ FinishRemovals
    \/ \E entry \in removedBranches : DeleteOneBranch(entry)
    \/ FinishClean
    \/ \E w \in Worktrees : ExternalEdit(w)
    \/ \E w \in Worktrees : ExternalCommit(w)
    \/ \E w \in Worktrees : ExternalSwitchBranch(w)
    \/ \E w \in Worktrees : ExternalAgentStart(w)
    \/ \E w \in Worktrees : ExternalUnregisterRecreate(w)
    \/ \E b \in Branches : ExternalBranchAdvance(b)
    \/ (phase = "Done" /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars

\* --- Safety Invariants ---

NoActiveAgentWorktreeDeleted == ~deletedWtWithAgent
NoUnseenDirtyWorktreeDeleted == ~deletedUnseenDirtyWt
NoChangedWorktreeDeleted == ~deletedChangedWt
NoUnregisteredDirDeleted == ~deletedUnregisteredDir
NoMovedBranchDeleted == ~deletedMovedBranch

=============================================================================
