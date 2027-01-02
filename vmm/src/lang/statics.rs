//! Module-level `static` values: frozen once when the program starts, kept as a template, and
//! copied for each reader.
//!
//! The compiler's start-up code calls `static_init(name, value)` for each static. The value is
//! frozen (so the template can't change and points into no process's heap) and kept under the
//! name. Every use is `static_get(name)`, which gives the reader its own mutable deep copy of the
//! template, so `let p = Origin; p.x = 1` changes only `p`. Handing out the frozen template itself
//! (no copy) is possible later as an optimisation for reads that never change it.
//! The table is kept per loaded program, so two programs in one OS process never see each
//! other's statics.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use crate::lang::frozen::freeze;
use crate::lang::types::Value;

type Table = Mutex<HashMap<(usize, String), Value>>;

fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(Default::default)
}

/// Freeze `value` and keep it as the static `name` of the program at `program`. A second call for
/// the same name replaces the first: start-up code runs once per run of the program.
pub fn init(program: usize, name: &str, value: &Value) -> Result<(), String> {
    let frozen = freeze(value).map_err(|reason| format!("static '{name}' can't be frozen: {reason}"))?;
    table().lock().unwrap().insert((program, name.to_string()), frozen);
    Ok(())
}

/// A mutable copy of the static `name`, or `None` if start-up code has not set it.
pub fn get(program: usize, name: &str) -> Option<Value> {
    let template = table().lock().unwrap().get(&(program, name.to_string())).cloned()?;
    // The lock is gone before the copy is made.
    crate::lang::frozen::thaw(&template).ok()
}

/// The frozen template of the static `name`, shared and not copied.
pub fn get_frozen(program: usize, name: &str) -> Option<Value> {
    table().lock().unwrap().get(&(program, name.to_string())).cloned()
}

type Cells = Mutex<HashMap<(usize, String), Arc<crate::lang::sync::Sync>>>;

fn cells() -> &'static Cells {
    static CELLS: OnceLock<Cells> = OnceLock::new();
    CELLS.get_or_init(Default::default)
}

/// Make the cell of the `shared static` `name`, holding a frozen copy of `value`. Every process
/// that asks for it gets this one cell. A second call replaces it (start-up code runs once).
pub fn init_shared(program: usize, name: &str, value: &Value) -> Result<(), String> {
    let cell = crate::lang::sync::Cell::new(value)
        .map_err(|reason| format!("shared static '{name}' can't be frozen: {reason}"))?;
    let cell = Arc::new(crate::lang::sync::Sync::Cell(cell));
    cells().lock().unwrap().insert((program, name.to_string()), cell);
    Ok(())
}

/// The cell of the `shared static` `name`.
pub fn get_shared(program: usize, name: &str) -> Option<Arc<crate::lang::sync::Sync>> {
    cells().lock().unwrap().get(&(program, name.to_string())).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, RwLock};

    #[test]
    fn each_read_is_its_own_mutable_copy_of_one_template_and_per_program() {
        let value = Value::Array(Arc::new(RwLock::new(vec![Value::Int(1)])));
        init(1, "Xs", &value).unwrap();
        let (Some(Value::Array(a)), Some(Value::Array(b))) = (get(1, "Xs"), get(1, "Xs")) else { panic!() };
        assert!(!Arc::ptr_eq(&a, &b), "two reads, two arrays");
        a.write().unwrap().push(Value::Int(2));
        assert_eq!(b.read().unwrap().len(), 1, "a change to one copy is seen by no other");
        let (Some(Value::Frozen(t)), Some(Value::Frozen(u))) = (get_frozen(1, "Xs"), get_frozen(1, "Xs")) else { panic!() };
        assert!(Arc::ptr_eq(&t, &u) && t.len() == 1, "the template is one frozen value, unchanged");
        assert!(get(2, "Xs").is_none());
    }

    #[test]
    fn a_static_that_can_change_is_refused() {
        let shared = Value::SharedInts(crate::lang::shared::Shared::from_ints(&[1]));
        assert!(init(3, "Bad", &shared).is_err());
    }
}
