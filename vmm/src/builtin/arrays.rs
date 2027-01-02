//! Reading and writing array items. Everything here can fail, and a failure ends the process.

use crate::bytecode::types::{describe, Ty};
use crate::lang::shared::Shared;
use crate::lang::types::Value;

pub fn outside(index: i64, length: usize) -> String {
    format!("index {} is outside an array of length {}", index, length)
}

pub fn wrong_index(index: &str) -> String {
    format!("an index must be int, got {}", index)
}

pub fn wrong_item(want: &str, item: &str) -> String {
    format!("this array holds {} items, so it can't hold {}", want, item)
}

/// The place that `index` stands for in an array of `length` items.
fn place(index: &Value, length: usize) -> Result<usize, String> {
    let Value::Int(index) = index else {
        return Err(wrong_index(&describe(index)));
    };
    match usize::try_from(*index) {
        Ok(place) if place < length => Ok(place),
        _ => Err(outside(*index, length)),
    }
}

fn int(item: &Value) -> Result<i64, String> {
    match item {
        Value::Int(item) => Ok(*item),
        item => Err(wrong_item("int", &describe(item))),
    }
}

fn boolean(item: &Value) -> Result<bool, String> {
    match item {
        Value::Bool(item) => Ok(*item),
        item => Err(wrong_item("bool", &describe(item))),
    }
}

/// The word and type of a number or bool field of a shared struct, named by `field`.
fn shared_field<'a>(view: &'a crate::lang::shared::SharedView, field: &Value) -> Result<(usize, &'a Ty), String> {
    let Value::String(name) = field else {
        return Err(format!("a field of a shared struct is named by a text, not {}", describe(field)));
    };
    view.word(name)
}

fn float(item: &Value) -> Result<f64, String> {
    match item {
        Value::Float(item) => Ok(*item),
        item => Err(wrong_item("float", &describe(item))),
    }
}

/// `array[index]`. Anything that has no items gives nil.
pub fn read(array: &Value, index: &Value) -> Result<Value, String> {
    Ok(match array {
        Value::Array(items) => {
            let items = items.read().unwrap();
            items[place(index, items.len())?].clone()
        }
        Value::IntArray(items) => {
            let items = items.read().unwrap();
            Value::Int(items[place(index, items.len())?])
        }
        Value::FloatArray(items) => {
            let items = items.read().unwrap();
            Value::Float(items[place(index, items.len())?])
        }
        Value::Frozen(items) => items.get(place(index, items.len())?).unwrap_or(Value::Nil),
        Value::SharedInts(items) => Value::Int(items.load(place(index, items.len())?) as i64),
        Value::SharedFloats(items) => {
            Value::Float(f64::from_bits(items.load(place(index, items.len())?)))
        }
        Value::SharedBools(items) => Value::Bool(items.load(place(index, items.len())?) != 0),
        Value::Object(object) => match index {
            Value::Int(index) => {
                object.read().unwrap().get_property(&index.to_string()).unwrap_or(Value::Nil)
            }
            _ => Value::Nil,
        },
        _ => Value::Nil,
    })
}

/// `array[index] = item`.
pub fn write(array: &Value, index: &Value, item: Value) -> Result<(), String> {
    match array {
        Value::Array(items) => {
            let mut items = items.write().unwrap();
            let place = place(index, items.len())?;
            let old = std::mem::replace(&mut items[place], item);
            // Freed after the lock is gone, because it can hold this array.
            drop(items);
            drop(old);
        }
        Value::IntArray(items) => {
            let mut items = items.write().unwrap();
            let place = place(index, items.len())?;
            items[place] = int(&item)?;
        }
        Value::FloatArray(items) => {
            let mut items = items.write().unwrap();
            let place = place(index, items.len())?;
            items[place] = float(&item)?;
        }
        Value::SharedInts(items) => items.store(place(index, items.len())?, int(&item)? as u64),
        Value::SharedFloats(items) => {
            items.store(place(index, items.len())?, float(&item)?.to_bits());
        }
        Value::SharedBools(items) => items.store(place(index, items.len())?, boolean(&item)? as u64),
        Value::Frozen(_) => return Err(crate::lang::frozen::CHANGE_REFUSED.to_string()),
        other => return Err(format!("can't store an item in {}", describe(other))),
    }
    Ok(())
}

/// The methods that can fail. `None` if `name` isn't one of them.
pub fn method(name: &str, args: &[Value]) -> Option<Result<Value, String>> {
    Some(match (name, args) {
        ("push", [array, item, ..]) => push(array, item),
        ("shared_add", [array, index, n]) => shared_add(array, index, n),
        ("shared_swap_if", [array, index, expected, new]) => swap_if(array, index, expected, new),
        ("push" | "shared_add" | "shared_swap_if", _) => {
            Err(format!("'{}' got the wrong number of arguments", name.trim_start_matches("shared_")))
        }
        _ => return None,
    })
}

fn push(array: &Value, item: &Value) -> Result<Value, String> {
    match array {
        Value::Array(items) => items.write().unwrap().push(item.clone()),
        Value::IntArray(items) => items.write().unwrap().push(int(item)?),
        Value::FloatArray(items) => items.write().unwrap().push(float(item)?),
        Value::Frozen(_) => return Err(crate::lang::frozen::CHANGE_REFUSED.to_string()),
        other => return Err(format!("can't push to {}", describe(other))),
    }
    Ok(Value::Nil)
}

fn not_shared(value: &Value) -> String {
    format!("{} isn't a shared array", describe(value))
}

/// Add to an item and return what it was, as one step.
fn shared_add(array: &Value, index: &Value, n: &Value) -> Result<Value, String> {
    match array {
        Value::SharedInts(items) => {
            let place = place(index, items.len())?;
            Ok(Value::Int(items.add_int(place, int(n)?)))
        }
        Value::SharedFloats(items) => {
            let place = place(index, items.len())?;
            Ok(Value::Float(items.add_float(place, float(n)?)))
        }
        Value::SharedStruct(view) => match shared_field(view, index)? {
            (place, Ty::Int) => Ok(Value::Int(view.block.add_int(place, int(n)?))),
            (place, Ty::Float) => Ok(Value::Float(view.block.add_float(place, float(n)?))),
            (_, ty) => Err(format!("can't add to a {ty} field")),
        },
        other => Err(not_shared(other)),
    }
}

/// Store `new` if the item is still `expected`, as one step. Returns whether it did.
fn swap_if(array: &Value, index: &Value, expected: &Value, new: &Value) -> Result<Value, String> {
    match array {
        Value::SharedInts(items) => {
            let place = place(index, items.len())?;
            let (expected, new) = (int(expected)?, int(new)?);
            Ok(Value::Bool(items.swap_if(place, expected as u64, new as u64)))
        }
        Value::SharedFloats(items) => {
            let place = place(index, items.len())?;
            let (expected, new) = (float(expected)?, float(new)?);
            Ok(Value::Bool(items.swap_if(place, expected.to_bits(), new.to_bits())))
        }
        Value::SharedBools(items) => {
            let place = place(index, items.len())?;
            let (expected, new) = (boolean(expected)?, boolean(new)?);
            Ok(Value::Bool(items.swap_if(place, expected as u64, new as u64)))
        }
        Value::SharedStruct(view) => {
            let (place, ty) = shared_field(view, index)?;
            let (expected, new) = (crate::lang::shared::to_word(ty, expected)?, crate::lang::shared::to_word(ty, new)?);
            Ok(Value::Bool(view.block.swap_if(place, expected, new)))
        }
        other => Err(not_shared(other)),
    }
}

/// Copy an array of numbers into a new shared one.
///
/// A general array will do too, if all its items have the type.
pub fn share(array: &Value, item: &Ty) -> Result<Value, String> {
    match (array, item) {
        (Value::IntArray(items), Ty::Int) => Ok(Value::SharedInts(Shared::from_ints(&items.read().unwrap()))),
        (Value::FloatArray(items), Ty::Float) => {
            Ok(Value::SharedFloats(Shared::from_floats(&items.read().unwrap())))
        }
        (Value::Array(items), Ty::Int) => {
            let items: Result<Vec<_>, _> = items.read().unwrap().iter().map(int).collect();
            Ok(Value::SharedInts(Shared::from_ints(&items?)))
        }
        (Value::Array(items), Ty::Float) => {
            let items: Result<Vec<_>, _> = items.read().unwrap().iter().map(float).collect();
            Ok(Value::SharedFloats(Shared::from_floats(&items?)))
        }
        (Value::Array(items), Ty::Bool) => {
            let items: Result<Vec<_>, _> = items.read().unwrap().iter().map(boolean).collect();
            Ok(Value::SharedBools(Shared::from_ints(&items?.into_iter().map(i64::from).collect::<Vec<_>>())))
        }
        (other, item) => Err(format!("{} can't be shared as an array of {}", describe(other), item)),
    }
}

/// Copy a struct of numbers, bools and structs of them into a new shared one. `layouts` are the
/// program's, which the struct's fields name.
pub fn share_struct(value: &Value, layouts: &[std::sync::Arc<crate::bytecode::types::Layout>]) -> Result<Value, String> {
    let layout = match value {
        Value::Object(object) => object.read().unwrap().layout.clone(),
        _ => None,
    };
    let layout = layout.ok_or_else(|| format!("{} can't be shared", describe(value)))?;
    let shape = crate::lang::shared::SharedShape::new(layouts, layout.id)?;
    Ok(Value::SharedStruct(crate::lang::shared::SharedView::share(value, &shape)?))
}
