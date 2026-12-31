# IonVM AI Context & Foundation

> **AI Mandate:** This document provides foundational context for AI agents working on the IonVM project. All changes must respect the actor-model isolation and preemptive scheduling constraints.

## Project Essence
IonVM is a research virtual machine written in Rust, designed for **actor-model concurrency**. It features a preemptive scheduler, prototype-based objects, and a custom bytecode format.

## Strategic Code Map
- **Scheduler & Core VM:** `vmm/src/vm/` (Preemptive scheduler, tail-call dispatch loop)
- **JIT Compiler:** `vmm/src/jit/` (LLVM JIT with loop/SLP auto-vectorization)
- **Instruction Set:** `vmm/src/bytecode/` (Instruction and Opcode definitions)
- **Data Model & Pattern Matching:** `vmm/src/lang/` (Value enum, unboxed arrays, pattern matching engine `matcher.rs`, string formatter `format.rs`)
- **Native Extension Loader & C-ABI:** `vmm/src/builtin/native/` (plugin loader, C ABI 2 of include/ion_c_abi.h, Rust plugins; handles in lang/handle.rs)
- **FFI Layer & Stdlib:** `vm-ffi/` (RawFfiFunction, FfiFunction inheritance, native Rust coroutines, standard library)
- **Native C Headers:** `include/ion_c_abi.h` (C-ABI plugin header for external shared libraries)
- **Frontend/Compiler:** the separate `vrka` repository (the Mesh language)

## Critical Constraints for AI
1. **Reduction Budget:** Every instruction costs a "reduction". Default timeslice is 3 instructions. Do not bypass the budget check in `vmm/src/vm/scheduler.rs`.
2. **Reference Counting:** The VM uses `Rc<RefCell<...>>` for shared state. Be careful with cycles.
3. **Bytecode Versioning:** Changes to the instruction set require updates in serialization (`vmm/src/bytecode_binary.rs`) and in the vrka compiler, which writes bytecode.
4. **Actor Isolation:** Processes must not share memory directly; all communication is via `SEND`/`RECEIVE` (mailboxes).

## Common Tasks for AI
- **Adding an Instruction:**
  - Update `Instruction` enum in `vmm/src/instruction.rs`.
  - Implement logic in `vmm/src/vm/ops/`.
  - Update serializer/deserializer in `vmm/src/bytecode_binary.rs`.
  - Update the vrka compiler if it should emit the instruction.
- **Debugging:**
  - Use `ionvm --debug` to see instruction-level traces.
  - Check `vmm/src/integration_tests.rs` for regression testing.
