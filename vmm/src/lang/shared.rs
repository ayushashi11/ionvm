//! Shared arrays: numbers that several processes can read and write at the same time.
//!
//! They live outside every process's memory and are freed when nobody holds them any more. Every
//! read and write is atomic, so an item is never half written, and all processes see them happen in
//! one order. Two writes to one item can still overwrite each other; `add` and `swap_if` can't.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

/// The items as bits. The type of the value that holds the block says if they are ints or floats.
#[derive(Clone, Debug)]
pub struct Shared(Arc<[AtomicU64]>);

impl Shared {
    pub fn from_ints(items: &[i64]) -> Shared {
        Shared(items.iter().map(|item| AtomicU64::new(*item as u64)).collect())
    }

    pub fn from_floats(items: &[f64]) -> Shared {
        Shared(items.iter().map(|item| AtomicU64::new(item.to_bits())).collect())
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Are these the same block, and not just equal ones?
    pub fn is(&self, other: &Shared) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn load(&self, place: usize) -> u64 {
        self.0[place].load(SeqCst)
    }

    pub fn store(&self, place: usize, bits: u64) {
        self.0[place].store(bits, SeqCst);
    }

    /// Add to an int, and return what it was.
    pub fn add_int(&self, place: usize, n: i64) -> i64 {
        self.0[place].fetch_add(n as u64, SeqCst) as i64
    }

    /// Add to a float, and return what it was.
    pub fn add_float(&self, place: usize, n: f64) -> f64 {
        let add = |bits| Some((f64::from_bits(bits) + n).to_bits());
        f64::from_bits(self.0[place].fetch_update(SeqCst, SeqCst, add).unwrap_or_default())
    }

    /// Store `new` if the item still has exactly these bits. Returns whether it did.
    pub fn swap_if(&self, place: usize, expected: u64, new: u64) -> bool {
        self.0[place].compare_exchange(expected, new, SeqCst, SeqCst).is_ok()
    }

    /// Give up this handle for an address and a length. Only `from_raw` can free it after that.
    pub(crate) fn into_raw(self) -> (*const AtomicU64, usize) {
        let length = self.0.len();
        (Arc::into_raw(self.0).cast(), length)
    }

    /// # Safety
    /// The parts must come from one `into_raw`, and be used here only once.
    pub(crate) unsafe fn from_raw(items: *const AtomicU64, length: usize) -> Shared {
        Shared(unsafe { Arc::from_raw(std::ptr::slice_from_raw_parts(items, length)) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn additions_from_many_threads_all_count() {
        let shared = Shared::from_floats(&[0.0]);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| (0..1000).for_each(|_| drop(shared.add_float(0, 1.0))));
            }
        });
        assert_eq!(f64::from_bits(shared.load(0)), 4000.0);
    }

    #[test]
    fn a_raw_handle_keeps_the_block_alive() {
        let shared = Shared::from_ints(&[7, 8]);
        let (items, length) = shared.clone().into_raw();
        drop(shared);
        let shared = unsafe { Shared::from_raw(items, length) };
        assert_eq!((shared.load(1), shared.len()), (8, 2));
        assert!(shared.swap_if(0, 7, 9) && !shared.swap_if(0, 7, 1));
        assert_eq!(shared.add_int(0, 1), 9);
    }
}
