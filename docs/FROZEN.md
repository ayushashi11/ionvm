# Frozen values

`freeze(x)` makes a deep immutable copy of `x` that every process can hold without a copy.

- Arrays become `Value::Frozen` (no lock). Records and enums become objects with `locked` set, which every
  write refuses (the same flag type objects already use).
- A frozen value holds only numbers, bools, text, nil and other frozen values. It has no process-heap pointer and
  no cycle: a value that contains itself, a function, a handle or a shared array/struct can't be frozen.
- A part reached twice stays one part. Freezing a frozen value returns it.
- `copy_value` (send, spawn arguments) hands a frozen value on as it is: no copy.
- `freeze` returns a `Result`: `ok(frozen)` or `err(reason)`. `thaw(x)` returns a mutable deep copy. `is_frozen(x)` is a bool.
- Changing a frozen array (`a[i] = v`, `push`) or a frozen record field ends the process with "can't change a frozen value".
- Native code has its own heap, so a frozen array enters native code as a copy that can change (as a `static`
  did before); the frozen value itself is untouched. A native read-only kind is future work.

Model: `IonShared.lean` (frozen nodes never change, hold only older nodes) and `IonSignal.lean`.
