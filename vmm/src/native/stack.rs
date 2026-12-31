//! Stacks for native code.
//!
//! Address space is reserved in large blocks and cut into stacks. The system only finds real memory
//! for the pages a stack touches. There is no guard page for each stack, because Linux limits the
//! number of separate mappings and 100,000 processes would go over it. Every compiled function
//! checks the limit before it does anything else.

use std::sync::{Arc, Mutex};

/// Address space for one stack.
pub(super) const STACK_SIZE: usize = 8 << 20;
/// A function may use this much of the stack for itself. The compiler refuses larger ones.
pub(super) const MAX_FRAME: usize = 16 << 10;
/// What stays free below the limit: one frame that hasn't been checked yet, a switch, and room for a
/// signal handler.
const RESERVE: usize = 64 << 10;
/// A returned stack keeps this much real memory.
const KEEP: usize = 16 << 10;
const STACKS_PER_BLOCK: usize = 32;

const _: () = assert!(RESERVE >= 2 * MAX_FRAME);

#[derive(Debug, Default)]
struct State {
    blocks: Vec<usize>,
    free: Vec<usize>,
}

#[derive(Debug, Default)]
pub(super) struct StackPool {
    state: Mutex<State>,
}

impl StackPool {
    pub(super) fn take(self: &Arc<Self>) -> Result<Stack, String> {
        let mut state = self.state.lock().unwrap();
        if state.free.is_empty() {
            let base = reserve_block().map_err(|e| format!("can't get a stack: {}", e))?;
            state.blocks.push(base);
            state.free.extend((0..STACKS_PER_BLOCK).rev().map(|i| base + i * STACK_SIZE));
        }
        let base = state.free.pop().unwrap();
        Ok(Stack { base, pool: Arc::clone(self) })
    }
}

impl Drop for StackPool {
    fn drop(&mut self) {
        for base in &self.state.get_mut().unwrap().blocks {
            // SAFETY: every `Stack` keeps the pool alive, so none is left.
            unsafe { libc::munmap(*base as *mut _, STACKS_PER_BLOCK * STACK_SIZE) };
        }
    }
}

fn reserve_block() -> std::io::Result<usize> {
    let size = STACKS_PER_BLOCK * STACK_SIZE;
    // SAFETY: this asks for new memory and touches none that exists.
    unsafe {
        let base = libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
            -1,
            0,
        );
        if base == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        // A huge page would give every small stack 2 MB of real memory.
        libc::madvise(base, size, libc::MADV_NOHUGEPAGE);
        Ok(base as usize)
    }
}

/// One stack. It goes back to the pool when dropped.
#[derive(Debug)]
pub(crate) struct Stack {
    base: usize,
    pool: Arc<StackPool>,
}

impl Stack {
    pub(super) fn top(&self) -> *mut u8 {
        (self.base + STACK_SIZE) as *mut u8
    }

    pub(super) fn limit(&self) -> usize {
        self.base + RESERVE
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        // SAFETY: this range belongs to this stack, and the call that used it is over.
        unsafe { libc::madvise(self.base as *mut _, STACK_SIZE - KEEP, libc::MADV_DONTNEED) };
        // If another thread panicked with the lock, the stack is just not used again.
        if let Ok(mut state) = self.pool.state.lock() {
            state.free.push(self.base);
        }
    }
}
