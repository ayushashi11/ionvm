//! Moving between a worker's stack and a native stack.
//!
//! A switch saves the registers that a call must preserve, stores the stack pointer in the
//! `Context`, and loads the other one. Everything else is already saved by the caller.

use std::arch::naked_asm;
use std::mem::offset_of;

use super::{Context, EntryFn, Status};

/// Switch from the worker's stack to the native one. Returns when native code switches back.
///
/// # Safety
/// `context.native_sp` must come from `prepare`, or from a `leave` that hasn't been resumed yet.
#[unsafe(naked)]
pub(super) unsafe extern "C" fn enter(context: *mut Context) {
    naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "mov [rdi + {host}], rsp",
        "mov rsp, [rdi + {native}]",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
        host = const offset_of!(Context, host_sp),
        native = const offset_of!(Context, native_sp),
    )
}

/// Switch from the native stack back to the worker's. Only native code calls this.
#[unsafe(naked)]
pub(super) unsafe extern "C" fn leave(context: *mut Context) {
    naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "mov [rdi + {native}], rsp",
        "mov rsp, [rdi + {host}]",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
        host = const offset_of!(Context, host_sp),
        native = const offset_of!(Context, native_sp),
    )
}

/// The first code on a native stack. `prepare` puts the context in r12 and the function in r13.
#[unsafe(naked)]
unsafe extern "C" fn first() {
    naked_asm!(
        "mov rdi, r12",
        "call r13",
        "mov dword ptr [r12 + {status}], {finished}",
        "mov rdi, r12",
        "call {leave}",
        // A finished call is never resumed.
        "ud2",
        status = const offset_of!(Context, status),
        finished = const Status::Finished as u32,
        leave = sym leave,
    )
}

/// Lay out a new stack so that the first `enter` calls `run(context)`. Returns its stack pointer.
///
/// # Safety
/// `top` must be the 16-byte aligned end of a writable stack that nothing uses.
pub(super) unsafe fn prepare(top: *mut u8, context: *mut Context, run: EntryFn) -> usize {
    // From the bottom: r15, r14, r13, r12, rbx, rbp, return address. The padding leaves the stack
    // 16-byte aligned when `first` starts.
    let frame = [0, 0, run as usize, context as usize, 0, 0, first as *const () as usize, 0, 0];
    unsafe {
        let start = top.cast::<[usize; 9]>().sub(1);
        start.write(frame);
        start as usize
    }
}
