//! Module-level `static` values: frozen once when the program starts, then read by every process
//! without a copy.
//!
//! The compiler's start-up code calls `static_init(name, value)` for each static. The value is
//! frozen (so it can't change and points into no process's heap) and kept under the name. Every
//! use is `static_get(name)`, which hands back the same frozen value: sharing, not copying.
//! The table is kept per loaded program, so two programs in one OS process never see each
//! other's statics.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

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

/// The static `name`, shared, or `None` if start-up code has not set it.
pub fn get(program: usize, name: &str) -> Option<Value> {
    table().lock().unwrap().get(&(program, name.to_string())).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, RwLock};

    #[test]
    fn a_static_is_shared_not_copied_and_per_program() {
        let value = Value::Array(Arc::new(RwLock::new(vec![Value::Int(1)])));
        init(1, "Xs", &value).unwrap();
        let (Some(Value::Frozen(a)), Some(Value::Frozen(b))) = (get(1, "Xs"), get(1, "Xs")) else { panic!() };
        assert!(Arc::ptr_eq(&a, &b));
        assert!(get(2, "Xs").is_none());
    }

    #[test]
    fn a_static_that_can_change_is_refused() {
        let shared = Value::SharedInts(crate::lang::shared::Shared::from_ints(&[1]));
        assert!(init(3, "Bad", &shared).is_err());
    }
}
