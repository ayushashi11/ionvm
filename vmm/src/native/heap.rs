//! A process's own memory, and its garbage collector.
//!
//! Native code allocates by moving a pointer. When the space is full, the collector copies every
//! object that is still in use to a new space, one after the other, and gives the old space back.
//! Nothing else ever frees an object. A process that ends gives up its whole space at once.
//!
//! The collector learns which objects are in use from the process's native stack. The compiler wrote
//! down, for each place where a function can stop, where on the stack its addresses are.

use std::alloc::Layout as Memory;
use std::collections::HashMap;
use std::ptr;

use super::shape::*;
use crate::lang::shared::Shared;

/// The first space of a process.
const FIRST: usize = 4 << 10;
/// Up to this size a space doubles whenever it is full, because small spaces fill up too often.
const EARLY: usize = 64 << 10;
/// The most memory for one process.
const LIMIT: usize = 32 << 30;
/// In a checking build, old spaces are kept this long, so that using one is noticed.
const KEPT: usize = 8;
/// A checking build overwrites old spaces with this. It isn't a valid header.
const DEAD: u64 = 0xdead_dead_dead_dead;

/// The heap is used up.
#[derive(Debug)]
pub(super) struct OutOfMemory;

#[derive(Debug)]
struct Space {
    start: *mut u64,
    size: usize,
}

impl Space {
    const EMPTY: Space = Space { start: ptr::null_mut(), size: 0 };

    fn memory(size: usize) -> Memory {
        Memory::from_size_align(size, 16).expect("the size is below LIMIT")
    }

    fn new(size: usize) -> Result<Space, OutOfMemory> {
        if size > LIMIT {
            return Err(OutOfMemory);
        }
        // SAFETY: the size isn't 0.
        let start = unsafe { std::alloc::alloc(Space::memory(size)) }.cast::<u64>();
        if start.is_null() { Err(OutOfMemory) } else { Ok(Space { start, size }) }
    }

    fn contains(&self, address: u64) -> bool {
        (address as usize).wrapping_sub(self.start as usize) < self.size
    }
}

impl Drop for Space {
    fn drop(&mut self) {
        if self.size > 0 {
            // SAFETY: `new` allocated it with this size.
            unsafe { std::alloc::dealloc(self.start.cast(), Space::memory(self.size)) };
        }
    }
}

/// Where the addresses are on the stack, for each place where native code can stop: the return
/// address, and the distances from the stack pointer.
#[derive(Debug, Default)]
pub(super) struct StackMaps(pub HashMap<usize, Box<[u32]>>);

/// Where a stopped native stack begins, for the collector.
#[derive(Clone, Copy)]
pub(super) struct Stopped {
    /// `native_sp` as `leave` left it. 0 if no native code has run yet.
    pub sp: usize,
}

/// The two ends of the free part of the space. Native code keeps them in its `Context`.
#[repr(C)]
#[derive(Debug)]
pub(super) struct Free {
    pub next: usize,
    pub end: usize,
}

#[derive(Debug)]
pub(super) struct Heap {
    space: Space,
    /// The size of the next space.
    wanted: usize,
    /// The shared arrays that objects here point to. Each holds the block it points to.
    shared: Vec<usize>,
    /// Collect at every allocation, and make mistakes show.
    checking: bool,
    old: Vec<Space>,
    /// This run's instance of each `static` it has read: an address in this heap, kept alive and
    /// moved by the collector.
    pub statics: Vec<(String, u64)>,
}

impl Heap {
    pub fn new(checking: bool) -> Heap {
        Heap { space: Space::EMPTY, wanted: FIRST, shared: Vec::new(), checking, old: Vec::new(), statics: Vec::new() }
    }

    fn used(&self, free: &Free) -> usize {
        if self.space.size == 0 { 0 } else { free.next - self.space.start as usize }
    }

    /// Make room for `size` bytes, by collecting if there isn't enough. Returns the number of bytes
    /// that the collector copied. All addresses change, except the ones in `roots` and on the stack,
    /// which are updated.
    ///
    /// # Safety
    /// `roots` and the stack must hold addresses of live objects, 0, or addresses of constants.
    pub unsafe fn reserve(
        &mut self,
        free: &mut Free,
        size: usize,
        roots: &mut [&mut u64],
        stack: Stopped,
        maps: &StackMaps,
        shapes: &Shapes,
    ) -> Result<usize, OutOfMemory> {
        if !self.checking && self.space.size > 0 && size <= self.space.start as usize + self.space.size - free.next {
            return Ok(0);
        }
        let used = self.used(free);
        let needed = used.checked_add(size).ok_or(OutOfMemory)?;
        let space = Space::new(self.wanted.max(needed.checked_next_multiple_of(16).ok_or(OutOfMemory)?))?;
        let mut copy = Copy { from: &self.space, to: space.start as usize, next: space.start as usize, shapes };
        // SAFETY: the caller promises that these are the addresses in use. The new space has room for
        // everything in the old one.
        unsafe {
            for root in roots {
                **root = copy.object(**root);
            }
            for (_, address) in self.statics.iter_mut() {
                *address = copy.object(*address);
            }
            copy.stack(stack, maps);
            copy.rest();
        }
        let next = copy.next;
        let live = next - space.start as usize;

        // A shared array that wasn't copied is gone, so its block loses a holder.
        self.shared.retain_mut(|address| {
            // SAFETY: the old space is still there. A copied object starts with its new address.
            unsafe {
                let first = *(*address as *const u64);
                if first & 1 == 1 {
                    *address = (first & !1) as usize;
                    return true;
                }
                free_shared(*address);
            }
            false
        });

        let old = std::mem::replace(&mut self.space, space);
        if self.checking && old.size > 0 {
            // SAFETY: nothing uses the old space any more.
            unsafe { std::slice::from_raw_parts_mut(old.start, old.size / 8).fill(DEAD) };
            if self.old.len() == KEPT {
                self.old.remove(0);
            }
            self.old.push(old);
        }

        let size_now = self.space.size;
        self.wanted = if size_now < EARLY || (live + size) * 4 > size_now {
            size_now.saturating_mul(2).min(LIMIT)
        } else if size_now > EARLY && (live + size) * 16 < size_now {
            (size_now / 2).next_multiple_of(16)
        } else {
            size_now
        };
        if self.checking {
            self.wanted = FIRST;
        }
        free.next = next;
        // A checking build leaves room for this one request, so the next one collects again.
        free.end = if self.checking { next + size } else { self.space.start as usize + size_now };
        Ok(live)
    }

    /// Remember a shared array object that was just made at this address.
    pub fn add_shared(&mut self, address: usize) {
        self.shared.push(address);
    }
}

impl Drop for Heap {
    fn drop(&mut self) {
        for address in &self.shared {
            // SAFETY: the space is freed after this.
            unsafe { free_shared(*address) };
        }
    }
}

// SAFETY: a heap has one owner at a time, and nothing in it belongs to a thread.
unsafe impl Send for Heap {}

/// # Safety
/// There must be a shared array object at `address`, and nothing may use it after this.
unsafe fn free_shared(address: usize) {
    unsafe {
        let object = address as *const u64;
        if kind(*object) == SYNC {
            drop(std::sync::Arc::from_raw(*object.add(1) as *const crate::lang::sync::Sync));
            return;
        }
        drop(Shared::from_raw(*object.add(1) as *const _, *object.add(2) as usize));
    }
}

/// A collection in progress.
struct Copy<'a> {
    from: &'a Space,
    to: usize,
    next: usize,
    shapes: &'a Shapes,
}

impl Copy<'_> {
    /// Move an object, unless it has moved already. Returns its new address. Constants live outside
    /// every heap and stay where they are.
    unsafe fn object(&mut self, address: u64) -> u64 {
        if !self.from.contains(address) {
            return address;
        }
        unsafe {
            let object = address as *mut u64;
            let first = *object;
            if first & 1 == 1 && first != DEAD {
                return first & !1;
            }
            let words = size_of(object, self.shapes) / 8;
            let new = self.next;
            ptr::copy_nonoverlapping(object, new as *mut u64, words);
            self.next += words * 8;
            *object = new as u64 | 1;
            new as u64
        }
    }

    unsafe fn slot(&mut self, slot: *mut u64) {
        unsafe { *slot = self.object(*slot) };
    }

    unsafe fn any(&mut self, slot: *mut u64) {
        unsafe {
            if *slot == REF {
                self.slot(slot.add(1));
            }
        }
    }

    /// Go through the objects that have moved, and move everything they point to.
    unsafe fn rest(&mut self) {
        let mut at = self.to;
        while at < self.next {
            // SAFETY: `at` is where a moved object starts, and `size_of` leads to the next.
            unsafe {
                let object = at as *mut u64;
                let header = *object;
                match kind(header) {
                    ITEMS => {
                        for i in 0..*object.add(1) as usize {
                            self.any(object.add(2 + 2 * i));
                        }
                    }
                    ARRAY | INT_ARRAY | FLOAT_ARRAY | RECORD => self.slot(object.add(2)),
                    OBJECT => {
                        for slot in &self.shapes.shapes[id(header) as usize].slots {
                            match slot_kind(&slot.ty) {
                                SlotKind::Word => {}
                                SlotKind::Ref => self.slot(object.add(slot.offset / 8)),
                                SlotKind::Any => self.any(object.add(slot.offset / 8)),
                            }
                        }
                    }
                    FUNCTION => {
                        self.any(object.add(2));
                        self.slot(object.add(4));
                    }
                    _ => {}
                }
                at += size_of(object, self.shapes);
            }
        }
    }

    /// Update the addresses in every frame of a stopped stack.
    unsafe fn stack(&mut self, stopped: Stopped, maps: &StackMaps) {
        if stopped.sp == 0 {
            return;
        }
        // SAFETY: `leave` pushed six registers, rbp last from here, above the return address. Every
        // compiled function keeps a frame pointer, so each frame leads to the one that called it. `first`
        // has none: `prepare` starts with 0 in rbp.
        unsafe {
            let mut frame = *((stopped.sp + 40) as *const usize);
            let mut place = *((stopped.sp + 48) as *const usize);
            let mut sp = stopped.sp + 56;
            while frame != 0 {
                // Cranelift writes nothing down for a place without live addresses.
                for offset in maps.0.get(&place).into_iter().flatten() {
                    self.slot((sp + *offset as usize) as *mut u64);
                }
                place = *((frame + 8) as *const usize);
                sp = frame + 16;
                frame = *(frame as *const usize);
            }
        }
    }
}

/// The size of an object in bytes.
///
/// # Safety
/// There must be an object at this address.
unsafe fn size_of(object: *const u64, shapes: &Shapes) -> usize {
    unsafe {
        let header = *object;
        match kind(header) {
            TEXT => START + (*object.add(1) as usize).next_multiple_of(8),
            ITEMS => START + 16 * *object.add(1) as usize,
            WORDS => START + 8 * *object.add(1) as usize,
            ARRAY | INT_ARRAY | FLOAT_ARRAY => ARRAY_SIZE,
            RECORD => RECORD_SIZE,
            OBJECT => shapes.shapes[id(header) as usize].size,
            FUNCTION => FUNCTION_SIZE,
            SHARED_INTS | SHARED_FLOATS | SHARED_BOOLS | SYNC => SHARED_SIZE,
            SHARED_STRUCT => SHARED_STRUCT_SIZE,
            _ => broken(header),
        }
    }
}

/// Memory is damaged, so the VM itself is wrong and going on could make it worse.
#[cold]
pub(super) fn broken(header: u64) -> ! {
    eprintln!("IonVM bug: a process's memory is damaged (found {header:#x} where an object should be)");
    std::process::abort();
}
