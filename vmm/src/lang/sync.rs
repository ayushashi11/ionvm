//! Shared cells, single-consume signals, claims and write guards.
//!
//! This is the model in model/IonSignal.lean:
//! - A **cell** holds one frozen value and a `busy` flag. Both sit behind one lock, so a
//!   compare-and-swap (`swap_if`) sees the flag and the value in one step and only succeeds while
//!   the flag is clear (trace `cas_must_check_busy`: without that, an update is lost).
//! - A **signal** is a FIFO list of waiting processes. `fire` wakes the oldest one only. A firing
//!   with nobody waiting is lost, so anything that must not be missed lives in a cell next to it.
//! - A **claim** is what a woken waiter holds. If it is dropped without `done` (the process died,
//!   or gave up) the firing goes to the next waiter.
//! - A **guard** is the writer's hold on a cell (`busy`). Releasing clears `busy` and then fires the
//!   cell's writer signal. Dropping a guard releases it, so a holder that dies frees the cell.
//! - Leaving a wait always fires (trace `leave_must_fire`): a waiter that had been woken and then
//!   goes away passes the firing on.
//!
//! Waking a parked process is the scheduler's job: `fire` only marks the waiter as woken and
//! queues its pid, and each worker drains the queue (`take_pending`) when it holds the scheduler.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::lang::frozen::freeze;
use crate::lang::types::Value;

#[derive(Debug)]
pub enum Sync {
    Cell(Cell),
    /// The wait side of a signal: it can wait, never fire. Copies are the same counted pointer.
    Signal(u64),
    /// The fire side of a signal. Whoever holds one owns publishing. When the last copy goes, the
    /// signal is closed and its waiters wake with `:Closed`.
    Trigger(Trigger),
    /// A waiter's place in the list of a signal, taken before it looks at its state.
    Ticket(u64),
    Claim(Claim),
    Guard(Guard),
}

#[derive(Debug)]
pub struct Trigger {
    pub id: u64,
}

impl Drop for Trigger {
    fn drop(&mut self) {
        close(self.id);
    }
}

/// What a waiter is woken with when the last trigger of its signal is gone.
pub const CLOSED: &str = ":Closed";

#[derive(Debug)]
struct CellState {
    value: Value,
    busy: bool,
}

#[derive(Debug)]
pub struct Cell {
    state: Mutex<CellState>,
    /// Writers that found the cell busy wait on this signal.
    pub writers: u64,
}

impl Cell {
    /// A cell holding a frozen copy of `value`.
    pub fn new(value: &Value) -> Result<Cell, String> {
        let value = freeze(value)?;
        let writers = new_signal();
        signals().cells.insert(writers);
        Ok(Cell { state: Mutex::new(CellState { value, busy: false }), writers })
    }

    fn lock(&self) -> MutexGuard<'_, CellState> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The snapshot: a frozen value, so it never changes under the reader.
    pub fn get(&self) -> Value {
        self.lock().value.clone()
    }

    /// Store `new` if the cell is not busy and still holds `old` (the very same snapshot).
    pub fn swap_if(&self, old: &Value, new: &Value) -> Result<bool, String> {
        let new = freeze(new)?;
        let mut state = self.lock();
        if state.busy || !same(&state.value, old) {
            return Ok(false);
        }
        state.value = new;
        Ok(true)
    }

    /// Store `new` unless a writer holds the cell.
    pub fn set(&self, new: &Value) -> Result<bool, String> {
        let new = freeze(new)?;
        let mut state = self.lock();
        if state.busy {
            return Ok(false);
        }
        state.value = new;
        Ok(true)
    }

    /// Take the writer's hold: `busy` goes from clear to set in one step.
    pub fn try_lock(&self) -> bool {
        let mut state = self.lock();
        if state.busy {
            return false;
        }
        state.busy = true;
        true
    }

    pub fn is_busy(&self) -> bool {
        self.lock().busy
    }
}

/// Is `given` what the cell holds? The same frozen value, or an equal one: a snapshot that went
/// through native code comes back as a copy, and a value equal to the stored one can stand in for
/// it, so this is a compare-and-swap on values.
fn same(stored: &Value, given: &Value) -> bool {
    let mut pairs = vec![(stored.clone(), given.clone(), 0usize)];
    while let Some((a, b, depth)) = pairs.pop() {
        if depth > 1000 {
            return false;
        }
        match (&a, &b) {
            (Value::Frozen(x), Value::Frozen(y)) if Arc::ptr_eq(x, y) => {}
            (Value::Object(x), Value::Object(y)) if Arc::ptr_eq(x, y) => {}
            (Value::Frozen(_), _) | (_, Value::Frozen(_)) => {
                let (left, right) = (items_of(&a), items_of(&b));
                let (Some(left), Some(right)) = (left, right) else { return false };
                if left.len() != right.len() {
                    return false;
                }
                pairs.extend(left.into_iter().zip(right).map(|(l, r)| (l, r, depth + 1)));
            }
            (Value::Array(_), Value::Array(_)) | (Value::IntArray(_), Value::IntArray(_)) | (Value::FloatArray(_), Value::FloatArray(_)) => {
                let (Some(left), Some(right)) = (items_of(&a), items_of(&b)) else { return false };
                if left.len() != right.len() {
                    return false;
                }
                pairs.extend(left.into_iter().zip(right).map(|(l, r)| (l, r, depth + 1)));
            }
            (Value::Object(x), Value::Object(y)) => {
                let (x, y) = (x.read().unwrap(), y.read().unwrap());
                if x.properties.len() != y.properties.len() || x.indexed.len() != y.indexed.len() {
                    return false;
                }
                for (name, property) in &x.properties {
                    match y.properties.get(name) {
                        Some(other) => pairs.push((property.value.clone(), other.value.clone(), depth + 1)),
                        None => return false,
                    }
                }
                for (l, r) in x.indexed.iter().zip(&y.indexed) {
                    match (l, r) {
                        (Some(l), Some(r)) => pairs.push((l.value.clone(), r.value.clone(), depth + 1)),
                        (None, None) => {}
                        _ => return false,
                    }
                }
            }
            _ => {
                if !a.eql(&b) {
                    return false;
                }
            }
        }
    }
    true
}

/// The items of an array, frozen or not.
fn items_of(value: &Value) -> Option<Vec<Value>> {
    Some(match value {
        Value::Frozen(items) => items.to_values(),
        Value::Array(items) => items.read().unwrap().clone(),
        Value::IntArray(items) => items.read().unwrap().iter().map(|n| Value::Int(*n)).collect(),
        Value::FloatArray(items) => items.read().unwrap().iter().map(|n| Value::Float(*n)).collect(),
        _ => return None,
    })
}

#[derive(Debug)]
pub struct Guard {
    cell: Arc<Sync>,
    released: AtomicBool,
}

impl Guard {
    /// Try to take the writer's hold on `cell`, which must be a `Sync::Cell`.
    pub fn take(cell: &Arc<Sync>) -> Option<Guard> {
        let Sync::Cell(inner) = &**cell else { return None };
        inner.try_lock().then(|| Guard { cell: cell.clone(), released: AtomicBool::new(false) })
    }

    fn inner(&self) -> &Cell {
        let Sync::Cell(cell) = &*self.cell else { unreachable!("a guard holds a cell") };
        cell
    }

    /// The value under the hold. Nobody else can change it meanwhile.
    pub fn get(&self) -> Value {
        self.inner().get()
    }

    /// Store `value` under the hold.
    pub fn store(&self, value: &Value) -> Result<(), String> {
        let value = freeze(value)?;
        self.inner().lock().value = value;
        Ok(())
    }

    /// Clear `busy`, then fire the writer signal. Once only.
    pub fn release(&self) {
        if self.released.swap(true, Ordering::SeqCst) {
            return;
        }
        let cell = self.inner();
        cell.lock().busy = false;
        fire(cell.writers, None);
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.release();
    }
}

pub fn new_claim(signal: u64, payload: Option<Value>) -> Claim {
    Claim { signal, payload, done: AtomicBool::new(false) }
}

#[derive(Debug)]
pub struct Claim {
    signal: u64,
    payload: Option<Value>,
    done: AtomicBool,
}

impl Claim {
    pub fn value(&self) -> Value {
        self.payload.clone().unwrap_or(Value::Nil)
    }

    /// The firing was used up: nothing is passed on.
    pub fn done(&self) {
        self.done.store(true, Ordering::SeqCst);
    }

    /// Give the firing back now: the next waiter gets it. Once only, and not after `done`.
    pub fn release(&self) {
        if !self.done.swap(true, Ordering::SeqCst) {
            fire(self.signal, self.payload.clone());
        }
    }

    /// Was the waiter woken because the last trigger is gone?
    pub fn is_closed(&self) -> bool {
        matches!(&self.payload, Some(Value::String(text)) if text == CLOSED)
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if !self.done.load(Ordering::SeqCst) {
            fire(self.signal, self.payload.take());
        }
    }
}

// ---- the table of signals ----

#[derive(Default)]
struct Signals {
    next: u64,
    /// Waiting processes of each signal, oldest first.
    waiters: HashMap<u64, VecDeque<usize>>,
    /// Processes that were woken and have not looked yet: the signal and its payload.
    woken: HashMap<usize, (u64, Option<Value>)>,
    /// Woken processes that a worker must move out of the waiting set.
    pending: Vec<usize>,
    /// What a signal is for, for a deadlock report: the writers' signal of a cell.
    cells: std::collections::HashSet<u64>,
    /// Signals whose last trigger is gone: nothing can fire them again.
    closed: std::collections::HashSet<u64>,
}

static SIGNALS: std::sync::OnceLock<Mutex<Signals>> = std::sync::OnceLock::new();

fn signals() -> MutexGuard<'static, Signals> {
    SIGNALS.get_or_init(Default::default).lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn new_signal() -> u64 {
    let mut table = signals();
    table.next += 1;
    table.next
}

/// The last trigger of `signal` is gone. Every waiter wakes with `:Closed`, and a waiter that
/// comes later is told at once.
pub fn close(signal: u64) {
    let mut table = signals();
    table.closed.insert(signal);
    // A waiter that already holds a firing (from another signal) keeps it, and keeps its place
    // here until it leaves; the others wake with `:Closed` (IonClose.lean, `close_wakes_unwoken`
    // and `close_keeps_held`).
    let listed: Vec<usize> = table.waiters.get(&signal).map(|list| list.iter().copied().collect()).unwrap_or_default();
    let (held, free): (Vec<usize>, Vec<usize>) = listed.into_iter().partition(|pid| table.woken.contains_key(pid));
    table.waiters.insert(signal, held.into_iter().collect());
    for pid in free {
        table.woken.insert(pid, (signal, Some(Value::String(CLOSED.to_string()))));
        table.pending.push(pid);
    }
}

pub fn is_closed(signal: u64) -> bool {
    signals().closed.contains(&signal)
}

/// What a process that waits on `signal` waits for, in words.
pub fn describe(signal: u64) -> String {
    if signals().cells.contains(&signal) {
        format!("a shared cell to be released (signal #{signal})")
    } else {
        format!("a firing of signal #{signal}")
    }
}

/// Join the waiters of `signal`, at the end.
pub fn enlist(signal: u64, pid: usize) {
    let mut table = signals();
    let list = table.waiters.entry(signal).or_default();
    if !list.contains(&pid) {
        list.push_back(pid);
    }
}

pub fn is_listed(signal: u64, pid: usize) -> bool {
    signals().waiters.get(&signal).is_some_and(|list| list.contains(&pid))
}

/// Wake the oldest waiter with `payload`. `false` when nobody waits: the firing is lost.
pub fn fire(signal: u64, payload: Option<Value>) -> bool {
    let mut table = signals();
    // The oldest waiter that holds no firing yet: a process that waits on several signals at once
    // (a `receive:` with `wait` arms) takes one firing at a time, and the others keep their place.
    let Signals { waiters, woken, .. } = &mut *table;
    let Some(list) = waiters.get_mut(&signal) else { return false };
    let Some(at) = list.iter().position(|pid| !woken.contains_key(pid)) else { return false };
    let pid = list.remove(at).unwrap();
    table.woken.insert(pid, (signal, payload));
    table.pending.push(pid);
    true
}

/// Leave the waiters of `signal`. A waiter that had been woken already passes the firing on.
pub fn cancel(signal: u64, pid: usize) {
    let mut table = signals();
    if let Some(list) = table.waiters.get_mut(&signal) {
        if let Some(at) = list.iter().position(|&p| p == pid) {
            list.remove(at);
            return;
        }
    }
    if table.woken.get(&pid).is_some_and(|(woken, _)| *woken == signal) {
        let (_, payload) = table.woken.remove(&pid).unwrap();
        drop(table);
        fire(signal, payload);
    }
}

/// The wake-up of `pid`, if it has one: its signal and payload.
pub fn take_woken(pid: usize) -> Option<(u64, Option<Value>)> {
    signals().woken.remove(&pid)
}

pub fn has_woken(pid: usize) -> bool {
    signals().woken.contains_key(&pid)
}

/// A process ended: it leaves every list, and a firing it had not looked at goes on.
pub fn process_end(pid: usize) {
    let passed = {
        let mut table = signals();
        for list in table.waiters.values_mut() {
            list.retain(|&p| p != pid);
        }
        table.pending.retain(|&p| p != pid);
        table.woken.remove(&pid)
    };
    if let Some((signal, payload)) = passed {
        fire(signal, payload);
    }
}

/// A process's name in the table: signals are shared by every VM in this OS process, and pids
/// start at 0 in each.
pub fn key(vm: usize, pid: usize) -> usize {
    (vm << 32) | (pid & 0xffff_ffff)
}

pub fn new_vm() -> usize {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
    NEXT.fetch_add(1, Ordering::SeqCst)
}

/// A firing delivered to a `receive:` with `wait` arms: a message to its own mailbox, which its arm
/// `(__signal: tag, value: v)` takes like any other.
pub fn signal_message(tag: i64, payload: Option<Value>) -> Value {
    let mut object = crate::lang::types::Object::new(None);
    object.set_property(SIGNAL_KEY, Value::Int(tag), crate::lang::types::Protection::Writeable);
    object.set_property("value", payload.unwrap_or(Value::Nil), crate::lang::types::Protection::Writeable);
    Value::Object(Arc::new(std::sync::RwLock::new(object)))
}

pub const SIGNAL_KEY: &str = "__signal";

/// The tag and payload of a message made by `signal_message`.
pub fn signal_message_parts(message: &Value) -> Option<(i64, Value)> {
    let Value::Object(object) = message else { return None };
    let object = object.read().unwrap();
    let Some(Value::Int(tag)) = object.get_property(SIGNAL_KEY) else { return None };
    Some((tag, object.get_property("value").unwrap_or(Value::Nil)))
}

/// The pids of VM `vm` that were woken since the last call. Those of other VMs stay queued.
pub fn take_pending(vm: usize) -> Vec<usize> {
    let mut table = signals();
    let (mine, rest): (Vec<usize>, Vec<usize>) = std::mem::take(&mut table.pending).into_iter().partition(|&k| k >> 32 == vm);
    table.pending = rest;
    mine.into_iter().map(|k| k & 0xffff_ffff).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::RwLock;

    fn array(items: Vec<Value>) -> Value {
        Value::Array(Arc::new(RwLock::new(items)))
    }

    #[test]
    fn a_firing_wakes_the_oldest_waiter_only_and_is_lost_with_none() {
        let s = new_signal();
        assert!(!fire(s, None), "nobody waits: lost");
        enlist(s, 101);
        enlist(s, 102);
        assert!(fire(s, Some(Value::Int(7))));
        assert_eq!(take_woken(101).map(|(_, p)| p), Some(Some(Value::Int(7))));
        assert!(take_woken(102).is_none() && is_listed(s, 102), "the second keeps waiting");
        cancel(s, 102);
        take_pending(0);
    }

    #[test]
    fn a_claim_dropped_without_done_goes_to_the_next_waiter() {
        let s = new_signal();
        enlist(s, 111);
        enlist(s, 112);
        fire(s, Some(Value::Int(1)));
        let (_, payload) = take_woken(111).unwrap();
        let claim = Claim { signal: s, payload, done: AtomicBool::new(false) };
        drop(claim);
        assert_eq!(take_woken(112).map(|(_, p)| p), Some(Some(Value::Int(1))));
        // With `done`, nothing is passed on.
        enlist(s, 113);
        let claim = Claim { signal: s, payload: None, done: AtomicBool::new(false) };
        claim.done();
        drop(claim);
        assert!(take_woken(113).is_none());
        cancel(s, 113);
        take_pending(0);
    }

    #[test]
    fn leaving_after_being_woken_passes_the_firing_on() {
        let s = new_signal();
        enlist(s, 121);
        enlist(s, 122);
        fire(s, None);
        assert!(has_woken(121));
        cancel(s, 121);
        assert!(has_woken(122), "leave must fire");
        process_end(122);
        take_pending(0);
    }

    #[test]
    fn closing_wakes_every_waiter_with_closed_and_a_later_waiter_is_told_at_once() {
        let s = new_signal();
        enlist(s, 151);
        enlist(s, 152);
        close(s);
        assert!(is_closed(s));
        for pid in [151, 152] {
            let (_, payload) = take_woken(pid).expect("woken by the close");
            assert_eq!(payload, Some(Value::String(CLOSED.to_string())));
        }
        assert!(!fire(s, None), "nobody is listed after a close");
        take_pending(0);
    }

    #[test]
    fn the_last_trigger_dropped_closes_the_signal_and_a_copy_keeps_it_open() {
        let id = new_signal();
        let trigger = Arc::new(Sync::Trigger(Trigger { id }));
        let copy = trigger.clone();
        drop(trigger);
        assert!(!is_closed(id), "a copy is still held");
        drop(copy);
        assert!(is_closed(id));
    }

    #[test]
    fn a_process_that_holds_a_firing_keeps_its_place_in_other_lists_and_is_not_fired_twice() {
        let a = new_signal();
        let b = new_signal();
        enlist(a, 161);
        enlist(b, 161);
        enlist(b, 162);
        assert!(fire(a, Some(Value::Int(1))));
        assert!(fire(b, Some(Value::Int(2))), "the second firing goes to the next waiter");
        assert_eq!(take_woken(161).map(|(s, _)| s), Some(a));
        assert_eq!(take_woken(162).map(|(s, _)| s), Some(b));
        assert!(is_listed(b, 161), "161 still waits on b");
        cancel(b, 161);
        take_pending(0);
    }

    #[test]
    fn a_signal_message_carries_its_tag_and_payload() {
        let message = signal_message(3, Some(Value::Int(9)));
        assert_eq!(signal_message_parts(&message), Some((3, Value::Int(9))));
        assert_eq!(signal_message_parts(&Value::Int(1)), None);
    }

    #[test]
    fn a_cas_only_succeeds_on_the_same_snapshot_and_while_not_busy() {
        let cell = Arc::new(Sync::Cell(Cell::new(&array(vec![Value::Int(1)])).unwrap()));
        let Sync::Cell(inner) = &*cell else { panic!() };
        let seen = inner.get();
        assert!(inner.swap_if(&seen, &array(vec![Value::Int(2)])).unwrap());
        assert!(!inner.swap_if(&seen, &array(vec![Value::Int(3)])).unwrap(), "a stale snapshot loses");
        let now = inner.get();
        let guard = Guard::take(&cell).unwrap();
        assert!(Guard::take(&cell).is_none(), "one writer at a time");
        assert!(!inner.swap_if(&now, &array(vec![Value::Int(4)])).unwrap(), "busy: the CAS waits its turn");
        guard.store(&array(vec![Value::Int(5)])).unwrap();
        drop(guard);
        assert!(!inner.is_busy(), "dropping the guard frees the cell");
        let Value::Frozen(items) = inner.get() else { panic!() };
        assert_eq!(items.get(0), Some(Value::Int(5)));
    }

    #[test]
    fn a_holder_release_wakes_a_waiter_that_found_the_cell_busy() {
        let cell = Arc::new(Sync::Cell(Cell::new(&Value::Int(0)).unwrap()));
        let Sync::Cell(inner) = &*cell else { panic!() };
        let guard = Guard::take(&cell).unwrap();
        // A plain writer: enlist, then see `busy`, then park (here: it stays listed).
        enlist(inner.writers, 141);
        assert!(inner.is_busy() && is_listed(inner.writers, 141));
        drop(guard);
        assert!(has_woken(141), "the release fires, and the waiter was already listed");
        process_end(141);
        take_pending(0);
    }

    #[test]
    fn a_holder_that_dies_frees_the_cell_and_wakes_a_writer() {
        let cell = Arc::new(Sync::Cell(Cell::new(&Value::Int(0)).unwrap()));
        let Sync::Cell(inner) = &*cell else { panic!() };
        let guard = Guard::take(&cell).unwrap();
        enlist(inner.writers, 131);
        drop(guard);
        assert!(has_woken(131));
        process_end(131);
        take_pending(0);
    }
}
