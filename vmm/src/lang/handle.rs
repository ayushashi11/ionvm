//! Handles: how a program holds something that lives outside the VM, such as a plugin's file,
//! socket or window.
//!
//! The VM keeps a table of every handle. A slot holds the kind, the owning process, a generation,
//! the plugin's own pointer and whether it is still open. A program holds a [`Handle`], which only
//! the VM makes, and every use is checked against the table. This is the model proved in
//! model/IonHandles.lean: a use reaches only an open entry of the right kind owned by the caller, a
//! closed handle never works again even when its slot is reused, and the close function runs once.

use std::ffi::c_void;
use std::sync::{Arc, Mutex};

/// The close function of a kind of resource.
pub type Close = unsafe extern "C" fn(resource: *mut c_void);

/// The value a program holds. Dropping the last copy closes the resource if it is still open.
#[derive(Debug)]
pub struct Handle {
    pub slot: u64,
    pub generation: u64,
    /// The function that closes it, always the VM's own: a Rust plugin has its own copy of this
    /// file, with its own table, so dropping a handle must never call into that copy.
    release: fn(u64, u64),
}

impl Drop for Handle {
    fn drop(&mut self) {
        (self.release)(self.slot, self.generation);
    }
}

pub struct Kind {
    pub name: String,
    pub close: Close,
}

struct Entry {
    kind: u32,
    owner: usize,
    generation: u64,
    ptr: usize,
    live: bool,
}

#[derive(Default)]
struct Table {
    slots: Vec<Entry>,
    /// Closed slots, to reuse with their next generation.
    free: Vec<usize>,
    kinds: Vec<Kind>,
}

static TABLE: Mutex<Table> = Mutex::new(Table { slots: Vec::new(), free: Vec::new(), kinds: Vec::new() });

fn table() -> std::sync::MutexGuard<'static, Table> {
    TABLE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Define a kind of resource. Kinds are never removed.
pub fn kind(name: &str, close: Close) -> u32 {
    let mut table = table();
    if let Some(i) = table.kinds.iter().position(|kind| kind.name == name) {
        table.kinds[i].close = close;
        return i as u32;
    }
    table.kinds.push(Kind { name: name.to_string(), close });
    (table.kinds.len() - 1) as u32
}

pub fn kind_name(kind: u32) -> Option<String> {
    table().kinds.get(kind as usize).map(|kind| kind.name.clone())
}

/// Make a handle to `ptr`, owned by process `owner`. `None` if the kind doesn't exist.
pub fn make(owner: usize, kind: u32, ptr: *mut c_void) -> Option<Arc<Handle>> {
    let mut table = table();
    if kind as usize >= table.kinds.len() {
        return None;
    }
    let (slot, generation) = match table.free.pop() {
        Some(slot) => {
            let entry = &mut table.slots[slot];
            entry.generation += 1;
            *entry = Entry { kind, owner, generation: entry.generation, ptr: ptr as usize, live: true };
            (slot, entry.generation)
        }
        None => {
            table.slots.push(Entry { kind, owner, generation: 0, ptr: ptr as usize, live: true });
            (table.slots.len() - 1, 0)
        }
    };
    Some(Arc::new(Handle { slot: slot as u64, generation, release }))
}

impl Table {
    /// `ok` in the model: open, same generation, owned by `p`.
    fn ok(&mut self, p: usize, slot: u64, generation: u64) -> Option<&mut Entry> {
        self.slots.get_mut(slot as usize).filter(|entry| entry.live && entry.generation == generation && entry.owner == p)
    }

    /// Mark the entry closed and give back what to run, outside the lock.
    fn shut(&mut self, slot: u64) -> (Close, usize) {
        let entry = &mut self.slots[slot as usize];
        entry.live = false;
        let ptr = std::mem::take(&mut entry.ptr);
        let close = self.kinds[entry.kind as usize].close;
        self.free.push(slot as usize);
        (close, ptr)
    }
}

/// `use` in the model: the plugin's pointer, if `p` owns this open handle of this kind.
pub fn resource(p: usize, kind: u32, handle: &Handle) -> Option<*mut c_void> {
    let mut table = table();
    let entry = table.ok(p, handle.slot, handle.generation)?;
    (entry.kind == kind).then_some(entry.ptr as *mut c_void)
}

/// The kind of an open handle that `p` owns.
pub fn kind_of(p: usize, handle: &Handle) -> Option<u32> {
    table().ok(p, handle.slot, handle.generation).map(|entry| entry.kind)
}

/// Close a handle that `p` owns and run its close function. `false` if `p` can't.
pub fn close(p: usize, handle: &Handle) -> bool {
    let shut = {
        let mut table = table();
        if table.ok(p, handle.slot, handle.generation).is_none() {
            return false;
        }
        table.shut(handle.slot)
    };
    run(shut);
    true
}

/// Move handles that `from` owns to `to`, as a message does. Others stay as they are, and so stay
/// unusable by `to`.
pub fn give(handles: &[Arc<Handle>], from: usize, to: usize) {
    let mut table = table();
    for handle in handles {
        if let Some(entry) = table.ok(from, handle.slot, handle.generation) {
            entry.owner = to;
        }
    }
}

/// Close every handle a process still owns: it has ended.
pub fn end(p: usize) {
    let shut: Vec<_> = {
        let mut table = table();
        let slots: Vec<u64> = (0..table.slots.len())
            .filter(|&i| table.slots[i].live && table.slots[i].owner == p)
            .map(|i| i as u64)
            .collect();
        slots.into_iter().map(|slot| table.shut(slot)).collect()
    };
    shut.into_iter().for_each(run);
}

/// The last copy of a handle is gone: close it if it is still open, whoever owns it.
fn release(slot: u64, generation: u64) {
    let shut = {
        let mut table = table();
        match table.slots.get(slot as usize) {
            Some(entry) if entry.live && entry.generation == generation => table.shut(slot),
            _ => return,
        }
    };
    run(shut);
}

fn run((close, ptr): (Close, usize)) {
    unsafe { close(ptr as *mut c_void) }
}

/// How many handles are open, for tests.
pub fn open_count() -> usize {
    table().slots.iter().filter(|entry| entry.live).count()
}
