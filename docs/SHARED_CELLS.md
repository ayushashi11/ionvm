# Shared cells, signals and the deadlock question

What `lang/sync.rs` provides, and how the language uses it (see the vrka `docs/grammar.md`, `shared static`).

- A **cell** holds one frozen value and a `busy` flag behind one lock. Reads are snapshots.
- A **signal** is a FIFO list of waiting processes (see SIGNALS.md for the trigger and sig handles). A firing wakes the oldest only; with nobody waiting it is lost.
- A writer that wants the cell takes the **guard** (`cell_lock`): enlist on the cell's writer signal, try to set `busy`, park if it is held, run the step again when woken. Releasing clears `busy` and then fires. A guard that is dropped releases, so a holder that dies frees the cell.
- The lock-free way (`optimistic` in Mesh) is `cell_swap_if` on a snapshot. It parks (`cell_wait_free`) only if the cell is held.
- Nothing waits by looping. Every wait parks the process on a signal.

## Default and opt-in

Mesh's `X.a = v`, `X.n += 1`, `X = v` on a `shared static` use the guard (exclusive). `optimistic X.a = v` uses the compare-and-swap. Both work in the interpreter and in `--native` code.

## Deadlock risk

A deadlock needs a process that holds one lock while it waits for another. The code the compiler writes for `X.a = v` works out the right-hand side and the indexes first, then takes the guard, copies, edits, stores and releases. No user code runs and no second cell is taken while it is held, so two shared statics changed in opposite orders (`A.n = B.n + 1` in one process, `B.n = A.n + 1` in another) cannot deadlock; a test covers it.

It can still happen if a program calls the low-level `cell_lock` itself (the built-ins are public, but marked internal), or takes a guard and then waits on a signal another process will only fire after taking the same cell.

**The VM does not detect or report a deadlock today.** When every process is parked (on a message, a signal or a cell), the workers wait and the program hangs; there is no report. A report (every process waiting, and on what) is a small later addition to the scheduler, not built.

A slow holder only delays the writers behind it: they are parked, not spinning, and are woken when it releases.
