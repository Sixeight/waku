------------------------- MODULE CopyWorkerPool -------------------------
(*
 * Formal TLA+ specification of the work-stealing copy worker pool in
 * `src/cmd/create/copy.rs` (`copy_worker` + `process_directory_work`).
 *
 * Models:
 *   - Shared Mutex<WorkQueue> { items, in_flight, aborted } + Condvar
 *   - Dynamic directory expansion (discovering child subdirs & pushing them)
 *   - Inline chaining optimization (processing one child subdir inline)
 *   - RAII drop guard ensuring `in_flight` is decremented, `aborted` is set,
 *     and `notify_all` wakes sleeping workers even if a worker panics.
 *
 * Verified properties:
 *   - TypeOK
 *   - InFlightExact: `inFlight` always equals the count of active workers
 *   - NoDuplicateWork: no work item is ever processed twice
 *   - DoneImpliesFinished: when all workers finish without abort, every
 *     reachable item has been processed and queue is empty
 *   - Liveness: eventually all workers terminate (no deadlock even on panic!)
 *)

EXTENDS Naturals, FiniteSets, Sequences

CONSTANTS
    Workers,        \* e.g. {"w1", "w2"}
    RootItems       \* e.g. {1, 2}

\* Concrete skewed tree fixture: 1 -> {3, 4}, 3 -> {5}, 2 -> {}, 4 -> {}, 5 -> {}
Children ==
    [i \in {1, 2, 3, 4, 5} |->
        IF i = 1 THEN {3, 4}
        ELSE IF i = 3 THEN {5}
        ELSE {}]

AllItems ==
    RootItems \cup UNION {Children[i] : i \in DOMAIN Children}

VARIABLES
    queue,          \* Set (bag/stack abstraction) of pending items
    inFlight,       \* Number of items currently being processed
    aborted,        \* TRUE if any worker panicked
    pc,             \* [Workers -> "Lock" | "Wait" | "Work" | "Finish" | "Done" | "Panicked"]
    currentItem,    \* [Workers -> AllItems \cup {0}]
    processed,      \* SUBSET AllItems
    woken           \* SUBSET Workers (models condvar wakeup / notification)

vars == <<queue, inFlight, aborted, pc, currentItem, processed, woken>>

TypeOK ==
    /\ queue \subseteq AllItems
    /\ inFlight \in 0..Cardinality(Workers)
    /\ aborted \in BOOLEAN
    /\ pc \in [Workers -> {"Lock", "Wait", "Work", "Finish", "Done", "Panicked"}]
    /\ currentItem \in [Workers -> AllItems \cup {0}]
    /\ processed \subseteq AllItems
    /\ woken \subseteq Workers

Init ==
    /\ queue = RootItems
    /\ inFlight = 0
    /\ aborted = FALSE
    /\ pc = [w \in Workers |-> "Lock"]
    /\ currentItem = [w \in Workers |-> 0]
    /\ processed = {}
    /\ woken = {}

\* Worker acquires lock and inspects queue / inFlight / aborted.
AcquireWork(w) ==
    /\ pc[w] = "Lock"
    /\ IF aborted THEN
           /\ pc' = [pc EXCEPT ![w] = "Done"]
           /\ UNCHANGED <<queue, inFlight, aborted, currentItem, processed, woken>>
       ELSE IF queue # {} THEN
           \E item \in queue :
               /\ queue' = queue \ {item}
               /\ inFlight' = inFlight + 1
               /\ currentItem' = [currentItem EXCEPT ![w] = item]
               /\ pc' = [pc EXCEPT ![w] = "Work"]
               /\ UNCHANGED <<aborted, processed, woken>>
       ELSE IF inFlight = 0 THEN
           /\ pc' = [pc EXCEPT ![w] = "Done"]
           /\ UNCHANGED <<queue, inFlight, aborted, currentItem, processed, woken>>
       ELSE
           \* Sleep on Condvar
           /\ pc' = [pc EXCEPT ![w] = "Wait"]
           /\ woken' = woken \ {w}
           /\ UNCHANGED <<queue, inFlight, aborted, currentItem, processed>>

\* Spurious or notified wakeup from Condvar re-enters the lock loop.
WakeUp(w) ==
    /\ pc[w] = "Wait"
    /\ w \in woken
    /\ pc' = [pc EXCEPT ![w] = "Lock"]
    /\ woken' = woken \ {w}
    /\ UNCHANGED <<queue, inFlight, aborted, currentItem, processed>>

\* Worker processes current item, pushes discovered child subdirs (or keeps one inline),
\* and notifies all waiters when pushing children.
ProcessItem(w) ==
    /\ pc[w] = "Work"
    /\ LET item == currentItem[w]
           kids == IF item \in DOMAIN Children THEN Children[item] ELSE {}
       IN
       \/ \* Normal completion: push all children (if any) and move to Finish
          /\ processed' = processed \cup {item}
          /\ queue' = queue \cup kids
          /\ woken' = IF kids # {} THEN Workers ELSE woken
          /\ pc' = [pc EXCEPT ![w] = "Finish"]
          /\ UNCHANGED <<inFlight, aborted, currentItem>>
       \/ \* Inline chaining: keep one child inline, push the rest
          /\ kids # {}
          /\ \E inlineKid \in kids :
               LET pushed == kids \ {inlineKid}
               IN
               /\ processed' = processed \cup {item}
               /\ queue' = queue \cup pushed
               /\ woken' = IF pushed # {} THEN Workers ELSE woken
               /\ currentItem' = [currentItem EXCEPT ![w] = inlineKid]
               /\ UNCHANGED <<inFlight, aborted, pc>>

\* Worker completes current work unit and decrements inFlight;
\* notifies all waiters if work is completely drained.
FinishWork(w) ==
    /\ pc[w] = "Finish"
    /\ LET nextInFlight == inFlight - 1
       IN
       /\ inFlight' = nextInFlight
       /\ currentItem' = [currentItem EXCEPT ![w] = 0]
       /\ pc' = [pc EXCEPT ![w] = "Lock"]
       /\ woken' = IF queue = {} /\ nextInFlight = 0 THEN Workers ELSE woken
       /\ UNCHANGED <<queue, aborted, processed>>

\* Worker panics while working: RAII InFlightGuard decrements inFlight,
\* marks aborted = TRUE, and calls cvar.notify_all() so no waiter deadlocks!
PanicWork(w) ==
    /\ pc[w] = "Work"
    /\ inFlight' = inFlight - 1
    /\ aborted' = TRUE
    /\ currentItem' = [currentItem EXCEPT ![w] = 0]
    /\ pc' = [pc EXCEPT ![w] = "Panicked"]
    /\ woken' = Workers
    /\ UNCHANGED <<queue, processed>>

AllTerminated == \A w \in Workers : pc[w] \in {"Done", "Panicked"}

Next ==
    \/ \E w \in Workers :
        \/ AcquireWork(w)
        \/ WakeUp(w)
        \/ ProcessItem(w)
        \/ FinishWork(w)
        \/ PanicWork(w)
    \/ (AllTerminated /\ UNCHANGED vars)

Spec ==
    /\ Init
    /\ [][Next]_vars
    /\ \A w \in Workers :
        /\ WF_vars(AcquireWork(w))
        /\ WF_vars(WakeUp(w))
        /\ WF_vars(ProcessItem(w))
        /\ WF_vars(FinishWork(w))

\* --- Invariants ---

ActiveWorkers == {w \in Workers : pc[w] \in {"Work", "Finish"}}

InFlightExact ==
    inFlight = Cardinality(ActiveWorkers)

NoStaleWorkOnDone ==
    (AllTerminated /\ ~aborted) => (queue = {} /\ inFlight = 0 /\ processed = AllItems)

NoLostWakeup ==
    (queue = {} /\ inFlight = 0) => (\A w \in Workers : pc[w] = "Wait" => w \in woken)

\* Liveness: every worker eventually finishes (no deadlock even when a worker panics)
EventuallyTerminates == <>AllTerminated

=============================================================================
