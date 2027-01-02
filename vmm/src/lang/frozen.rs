//! Frozen values: deep, immutable values that every process can hold without a copy.
//!
//! `freeze` copies a value once, bottom up, into a tree that nothing can change: arrays become
//! `Value::Frozen`, which has no lock, and records and enums become objects with `locked` set, which
//! every write refuses. A frozen value holds only numbers, bools, text, nil and other frozen values,
//! so it points into no process's own heap and has no cycle (a value that contains itself can't
//! be frozen). `copy_value` hands a frozen value on as it is, so sending one costs nothing.
//! This is the model of `model/IonShared.lean` (frozen nodes) in the VM.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use crate::lang::types::{Object, Property, Value};

/// The items of a frozen array. There is no lock: nobody can change them.
#[derive(Debug, Clone)]
pub enum Frozen {
    Values(Vec<Value>),
    Ints(Vec<i64>),
    Floats(Vec<f64>),
}

impl Frozen {
    pub fn len(&self) -> usize {
        match self {
            Frozen::Values(items) => items.len(),
            Frozen::Ints(items) => items.len(),
            Frozen::Floats(items) => items.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, index: usize) -> Option<Value> {
        match self {
            Frozen::Values(items) => items.get(index).cloned(),
            Frozen::Ints(items) => items.get(index).copied().map(Value::Int),
            Frozen::Floats(items) => items.get(index).copied().map(Value::Float),
        }
    }

    /// The items as values.
    pub fn to_values(&self) -> Vec<Value> {
        (0..self.len()).filter_map(|i| self.get(i)).collect()
    }

    pub fn same(&self, other: &Frozen) -> bool {
        match (self, other) {
            (Frozen::Values(a), Frozen::Values(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.eql(b)),
            (Frozen::Ints(a), Frozen::Ints(b)) => a == b,
            (Frozen::Floats(a), Frozen::Floats(b)) => a == b,
            _ => false,
        }
    }
}

/// How deep a value can be and still be frozen or thawed (the work is recursive).
const MAX_DEPTH: usize = 1000;

/// The message of every refused change.
pub const CHANGE_REFUSED: &str = "can't change a frozen value";

/// Is this value, and everything in it, immutable? Numbers, bools, text and nil always are.
pub fn is_frozen(value: &Value) -> bool {
    match value {
        Value::Int(_) | Value::Float(_) | Value::Bool(_) | Value::String(_) | Value::Nil => true,
        Value::V4Int(_) | Value::V4Float(_) | Value::V4Bool(_) => true,
        Value::Frozen(_) => true,
        Value::Sync(sync) => is_signal_handle(sync),
        Value::Object(object) => object.read().unwrap().locked,
        _ => false,
    }
}

/// A signal's two sides are counted pointers that hold no heap data, so a frozen value may carry them.
fn is_signal_handle(sync: &crate::lang::sync::Sync) -> bool {
    matches!(sync, crate::lang::sync::Sync::Signal(_) | crate::lang::sync::Sync::Trigger(_))
}

/// Freeze a value: a deep immutable copy. Parts that are frozen already are reused, and a part
/// reached twice stays one part. Fails for what can change or can't be shared: shared arrays and
/// structs, handles, functions, and a value that contains itself.
pub fn freeze(value: &Value) -> Result<Value, String> {
    Freezer::default().value(value, 0)
}

#[derive(Default)]
struct Freezer {
    done: HashMap<usize, Value>,
    open: HashSet<usize>,
}

impl Freezer {
    fn value(&mut self, value: &Value, depth: usize) -> Result<Value, String> {
        if depth > MAX_DEPTH {
            return Err("can't freeze a value this deep".to_string());
        }
        let address = match value {
            Value::Int(_) | Value::Float(_) | Value::Bool(_) | Value::String(_) | Value::Nil => return Ok(value.clone()),
            Value::V4Int(_) | Value::V4Float(_) | Value::V4Bool(_) | Value::Frozen(_) => return Ok(value.clone()),
            Value::Object(object) if object.read().unwrap().locked => return Ok(value.clone()),
            Value::Array(items) => Arc::as_ptr(items) as usize,
            Value::IntArray(items) => Arc::as_ptr(items) as usize,
            Value::FloatArray(items) => Arc::as_ptr(items) as usize,
            Value::Object(object) => Arc::as_ptr(object) as usize,
            Value::Function(_) => return Err("can't freeze a function".to_string()),
            Value::Handle(_) => return Err("can't freeze a handle".to_string()),
            Value::Sync(sync) if is_signal_handle(sync) => return Ok(value.clone()),
            Value::Sync(_) => return Err("can't freeze a shared cell, claim or ticket".to_string()),
            Value::SharedInts(_) | Value::SharedFloats(_) | Value::SharedBools(_) | Value::SharedStruct(_) => {
                return Err("can't freeze a shared value: it can change".to_string())
            }
        };
        if let Some(done) = self.done.get(&address) {
            return Ok(done.clone());
        }
        if !self.open.insert(address) {
            return Err("can't freeze a value that contains itself".to_string());
        }
        let frozen = match value {
            Value::Array(items) => {
                let items = items.read().unwrap().clone();
                let items = items.iter().map(|item| self.value(item, depth + 1)).collect::<Result<Vec<_>, _>>()?;
                Value::Frozen(Arc::new(Frozen::Values(items)))
            }
            Value::IntArray(items) => Value::Frozen(Arc::new(Frozen::Ints(items.read().unwrap().clone()))),
            Value::FloatArray(items) => Value::Frozen(Arc::new(Frozen::Floats(items.read().unwrap().clone()))),
            Value::Object(object) => {
                let from = object.read().unwrap().clone();
                if let Some(prototype) = &from.prototype {
                    if !prototype.read().unwrap().locked {
                        return Err("can't freeze a value whose type can change".to_string());
                    }
                }
                let mut to = Object::new(from.prototype.clone());
                to.layout = from.layout.clone();
                for (name, property) in &from.properties {
                    let value = self.value(&property.value, depth + 1)?;
                    to.properties.insert(name.clone(), Property { value, protection: property.protection });
                }
                for (at, property) in from.indexed.iter().enumerate() {
                    to.indexed.push(match property {
                        Some(property) => Some(Property {
                            value: self.value(&property.value, depth + 1)?,
                            protection: property.protection,
                        }),
                        None => None,
                    });
                    let _ = at;
                }
                to.locked = true;
                to.frozen = true;
                Value::Object(Arc::new(RwLock::new(to)))
            }
            _ => unreachable!("only containers get here"),
        };
        self.open.remove(&address);
        self.done.insert(address, frozen.clone());
        Ok(frozen)
    }
}

/// A mutable deep copy of a frozen value, for a process that wants to change a copy of it.
/// Values that are not frozen are copied as they are by `copy_value`'s rules: this only
/// converts frozen arrays and records, and is the identity on everything else.
pub fn thaw(value: &Value) -> Result<Value, String> {
    Thawer::default().value(value, 0)
}

#[derive(Default)]
struct Thawer {
    done: HashMap<usize, Value>,
}

impl Thawer {
    fn value(&mut self, value: &Value, depth: usize) -> Result<Value, String> {
        if depth > MAX_DEPTH {
            return Err("can't thaw a value this deep".to_string());
        }
        let address = match value {
            Value::Frozen(items) => Arc::as_ptr(items) as usize,
            Value::Object(object) if object.read().unwrap().locked => Arc::as_ptr(object) as usize,
            _ => return Ok(value.clone()),
        };
        if let Some(done) = self.done.get(&address) {
            return Ok(done.clone());
        }
        let thawed = match value {
            Value::Frozen(items) => match &**items {
                Frozen::Values(items) => {
                    let items = items.iter().map(|item| self.value(item, depth + 1)).collect::<Result<Vec<_>, _>>()?;
                    Value::Array(Arc::new(RwLock::new(items)))
                }
                Frozen::Ints(items) => Value::IntArray(Arc::new(RwLock::new(items.clone()))),
                Frozen::Floats(items) => Value::FloatArray(Arc::new(RwLock::new(items.clone()))),
            },
            Value::Object(object) => {
                let from = object.read().unwrap().clone();
                let mut to = Object::new(from.prototype.clone());
                to.layout = from.layout.clone();
                for (name, property) in &from.properties {
                    let value = self.value(&property.value, depth + 1)?;
                    to.properties.insert(name.clone(), Property { value, protection: property.protection });
                }
                for property in &from.indexed {
                    to.indexed.push(match property {
                        Some(property) => Some(Property {
                            value: self.value(&property.value, depth + 1)?,
                            protection: property.protection,
                        }),
                        None => None,
                    });
                }
                Value::Object(Arc::new(RwLock::new(to)))
            }
            _ => unreachable!("only frozen values get here"),
        };
        self.done.insert(address, thawed.clone());
        Ok(thawed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::types::Protection;

    fn array(items: Vec<Value>) -> Value {
        Value::Array(Arc::new(RwLock::new(items)))
    }

    fn record(fields: Vec<(&str, Value)>) -> Value {
        let mut object = Object::new(None);
        for (name, value) in fields {
            object.set_property(name, value, Protection::Writeable);
        }
        Value::Object(Arc::new(RwLock::new(object)))
    }

    #[test]
    fn freezing_copies_and_the_original_can_still_change() {
        let original = array(vec![Value::Int(1), Value::Int(2)]);
        let frozen = freeze(&original).unwrap();
        let Value::Array(items) = &original else { unreachable!() };
        items.write().unwrap()[0] = Value::Int(9);
        let Value::Frozen(frozen_items) = &frozen else { panic!("not frozen") };
        assert_eq!(frozen_items.get(0), Some(Value::Int(1)));
        assert!(is_frozen(&frozen));
        assert!(!is_frozen(&original));
    }

    #[test]
    fn a_frozen_record_is_locked_all_the_way_down() {
        let value = record(vec![("a", Value::Int(1)), ("b", array(vec![Value::String("x".into())]))]);
        let frozen = freeze(&value).unwrap();
        let Value::Object(object) = &frozen else { panic!() };
        assert!(object.read().unwrap().locked);
        let Some(inner) = object.read().unwrap().get_property("b") else { panic!() };
        assert!(matches!(inner, Value::Frozen(_)));
    }

    #[test]
    fn a_part_reached_twice_stays_one_part() {
        let shared = array(vec![Value::Int(7)]);
        let value = array(vec![shared.clone(), shared]);
        let Value::Frozen(frozen) = freeze(&value).unwrap() else { panic!() };
        let (Some(Value::Frozen(a)), Some(Value::Frozen(b))) = (frozen.get(0), frozen.get(1)) else { panic!() };
        assert!(Arc::ptr_eq(&a, &b));
    }

    #[test]
    fn what_can_change_or_cannot_be_shared_is_refused() {
        let shared = Value::SharedInts(crate::lang::shared::Shared::from_ints(&[1]));
        assert!(freeze(&shared).is_err());
        assert!(freeze(&array(vec![shared])).is_err());
        let me = record(vec![]);
        let Value::Object(object) = &me else { unreachable!() };
        object.write().unwrap().set_property("me", me.clone(), Protection::Writeable);
        let error = freeze(&me).unwrap_err();
        assert!(error.contains("contains itself"), "{error}");
    }

    #[test]
    fn freezing_a_frozen_value_is_free_and_thaw_gives_a_copy_that_can_change() {
        let frozen = freeze(&array(vec![Value::Int(1)])).unwrap();
        let again = freeze(&frozen).unwrap();
        let (Value::Frozen(a), Value::Frozen(b)) = (&frozen, &again) else { panic!() };
        assert!(Arc::ptr_eq(a, b));
        let thawed = thaw(&frozen).unwrap();
        let Value::Array(items) = &thawed else { panic!("not an array") };
        items.write().unwrap().push(Value::Int(2));
        assert_eq!(a.len(), 1, "the frozen value is unchanged");
    }

    #[test]
    fn a_frozen_record_is_refused_by_the_write_path() {
        let frozen = freeze(&record(vec![("a", Value::Int(1))])).unwrap();
        let error = crate::builtin::properties::set_property(&frozen, "a", Value::Int(2), false);
        assert!(error.is_err(), "{error:?}");
    }
}
