# Signals: trigger, sig, tickets, closing, and `wait` arms in a receive

Design: plans/signals.md in the project files. Model: model/IonSignal.lean (tokens, claims, the
cell writer), model/IonClose.lean (closing, one firing per process). Code: `lang/sync.rs`,
`vm/executor.rs` (`sync_call`), `vm/process.rs` (`pump_signals`, `leave_signals`).

## Two handles
`signal()` gives an array of two values: the **trigger** (`Sync::Trigger`) and the **sig**
(`Sync::Signal`). Only the trigger can fire (`signal_fire`), only the sig can wait (`signal_wait`,
`signal_enlist`, `receive_enlist`); the VM refuses the wrong one like any handle of the wrong kind.
Copies are counted pointers (the same `Arc`), can be sent, passed to `spawn`, and are allowed inside
frozen values (`lang/frozen.rs`: `is_signal_handle`); cells, claims and tickets are not.

## Closing
When the last `Sync::Trigger` value is dropped (`Drop for Trigger`, so when its holders end, or the
register that held it is overwritten or collected), `close(signal)` runs: the signal is closed,
every listed waiter that holds no firing yet is woken with the text `:Closed` (`sync::CLOSED`),
and a waiter that holds a firing from another signal keeps it and keeps its place until it leaves.
A later `signal_wait` on a closed signal returns a closed claim at once (`claim_closed`). Nothing
can fire a closed signal because firing needs a trigger. The drop is prompt when a process ends;
while a process runs, a trigger can stay alive in a dead register until it is reused or collected.

## Tickets: wait for a state without missing a firing
`signal_enlist(sig)` joins the waiters now and gives a ticket; `ticket_wait(t)` parks until woken
(or returns at once if a firing already came) and gives a claim; `ticket_cancel(t)` leaves, and a
firing it already held goes to the next waiter; `claim_release(c)` gives a firing on without using
it. `wait sig until cond:` in vrka is these in a loop. The waiter is on the list before it looks at
the state, so a firing in between is not lost; it parks, it never spins.

If the condition reads `shared static`s, vrka holds them (`cell_lock`, in name order, before it
enlists) for the check and then for the block, and lets go before it parks. The block changes them
with `cell_store` (a store that keeps the hold), and the hold ends with `cell_release`. So the check
and the take are one step. Nothing waits on a second lock while holding the first: the compiler
refuses a block that waits, receives, spawns, leaves early or changes a static it does not hold.

## `receive:` with `wait` arms
A process can be enlisted on several signals at once (`Process::sig_tags`: signal id and the tag of
its arm). `fire` gives a firing to the oldest listed waiter that holds none yet, so one process holds
at most one (`lang::sync::tests::a_process_that_holds_a_firing_keeps_its_place...`). While the
process is in a `receive` wait (`WaitReason::Scan`), a firing also wakes it (`wake_signalled`,
`has_news`), and `recv_wait` turns the firing into a message `(__signal: tag, value: v)` in the
process's own mailbox (`pump_signals`), which the arm for that tag takes. Messages already in the
mailbox come first. Every arm starts with `signal_leave`, which leaves the signals and gives a
firing that was turned into a message but not taken to the next waiter. A firing taken by an arm is
used up; if the process dies inside the arm, it is not given on.

All of this runs with `--native`: the built-ins are `Need::Sync` steps (`native/plan.rs`), and
`recv_wait` is shared with the interpreter.
