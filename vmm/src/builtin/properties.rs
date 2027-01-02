use std::sync::{Arc, RwLock};
use crate::lang::types::{Function, FunctionType, Protection, Value};

fn native_bound_func(name: &str, arg_count: usize, this_val: &Value) -> Value {
    let mut f = Function::new(name.to_string(), Vec::new(), 0, arg_count, FunctionType::Native);
    f.bound_this = Some(this_val.clone());
    Value::Function(Arc::new(RwLock::new(f)))
}

fn bytecode_bound_func(name: &str, this_val: &Value) -> Value {
    let mut f = Function::new(name.to_string(), Vec::new(), 0, 0, FunctionType::Regular);
    f.bound_this = Some(this_val.clone());
    Value::Function(Arc::new(RwLock::new(f)))
}

pub fn get_property(val: &Value, key: &str, _is_this: bool) -> Option<Value> {
    match val {
        Value::Object(obj) => {
            if let Some(prop_val) = obj.read().unwrap().get_property(key) {
                if let Value::Function(ref func) = prop_val {
                    // A method gets the object it was read from. A closure, or a method that already
                    // has its object, is a value like any other and stays the same function.
                    let mut cloned = {
                        let func = func.read().unwrap();
                        if func.bound_this.is_some() || matches!(func.fn_type, FunctionType::Closure) {
                            drop(func);
                            return Some(prop_val);
                        }
                        func.clone()
                    };
                    cloned.bound_this = Some(val.clone());
                    Some(Value::Function(Arc::new(RwLock::new(cloned))))
                } else {
                    Some(prop_val)
                }
            } else {
                None
            }
        }
        Value::String(s) => match key {
            "length" => Some(Value::Int(s.len() as i64)),
            "trim" => Some(native_bound_func("str_trim", 0, val)),
            "trim_start" | "lstrip" => Some(native_bound_func("str_trim_start", 0, val)),
            "trim_end" | "rstrip" => Some(native_bound_func("str_trim_end", 0, val)),
            "replace" => Some(native_bound_func("str_replace", 2, val)),
            "split" => Some(native_bound_func("str_split", 1, val)),
            "slice" => Some(native_bound_func("str_slice", 2, val)),
            "starts_with" | "startswith" => Some(native_bound_func("str_starts_with", 1, val)),
            "ends_with" | "endswith" => Some(native_bound_func("str_ends_with", 1, val)),
            "index_of" => Some(native_bound_func("str_index_of", 1, val)),
            "repeat" => Some(native_bound_func("str_repeat", 1, val)),
            "to_int" => Some(native_bound_func("str_to_int", 0, val)),
            "char_at" => Some(native_bound_func("str_char_at", 1, val)),
            "to_string" | "__ionvm.prelude.String.#ToString.to_string" => {
                Some(bytecode_bound_func("__ionvm.prelude.String.#ToString.to_string", val))
            }
            _ => None,
        },
        Value::Float(f) => match key {
            "is_nan" => Some(Value::Bool(f.is_nan())),
            "is_infinite" => Some(Value::Bool(f.is_infinite())),
            "to_string" | "__ionvm.prelude.Float.#ToString.to_string" => {
                Some(bytecode_bound_func("__ionvm.prelude.Float.#ToString.to_string", val))
            }
            _ => None,
        },
        Value::Int(_) if key == "div" => Some(native_bound_func("int_div", 1, val)),
        Value::Int(_) if key == "to_string" || key == "__ionvm.prelude.Int.#ToString.to_string" => {
            Some(bytecode_bound_func("__ionvm.prelude.Int.#ToString.to_string", val))
        }
        Value::Bool(_) if key == "to_string" || key == "__ionvm.prelude.Bool.#ToString.to_string" => {
            Some(bytecode_bound_func("__ionvm.prelude.Bool.#ToString.to_string", val))
        }
        Value::Array(arr) => match key {
            "length" => Some(Value::Int(arr.read().unwrap().len() as i64)),
            "push" => Some(native_bound_func("push", 1, val)),
            "pop" => Some(native_bound_func("pop", 0, val)),
            "get" => Some(native_bound_func("get", 1, val)),
            _ => None,
        },
        Value::IntArray(arr) => match key {
            "length" => Some(Value::Int(arr.read().unwrap().len() as i64)),
            "push" => Some(native_bound_func("push", 1, val)),
            "pop" => Some(native_bound_func("pop", 0, val)),
            "get" => Some(native_bound_func("get", 1, val)),
            _ => None,
        },
        Value::Frozen(items) => match key {
            "length" => Some(Value::Int(items.len() as i64)),
            "get" => Some(native_bound_func("get", 1, val)),
            _ => None,
        },
        Value::SharedBools(items) => match key {
            "length" => Some(Value::Int(items.len() as i64)),
            "get" => Some(native_bound_func("get", 1, val)),
            "swap_if" => Some(native_bound_func("shared_swap_if", 3, val)),
            _ => None,
        },
        Value::SharedStruct(view) => match view.get(key) {
            Some(value) => Some(value),
            None if key == "add" => Some(native_bound_func("shared_add", 2, val)),
            None if key == "swap_if" => Some(native_bound_func("shared_swap_if", 3, val)),
            None => None,
        },
        Value::SharedInts(items) | Value::SharedFloats(items) => match key {
            "length" => Some(Value::Int(items.len() as i64)),
            "get" => Some(native_bound_func("get", 1, val)),
            "add" => Some(native_bound_func("shared_add", 2, val)),
            "swap_if" => Some(native_bound_func("shared_swap_if", 3, val)),
            _ => None,
        },
        Value::FloatArray(arr) => match key {
            "length" => Some(Value::Int(arr.read().unwrap().len() as i64)),
            "push" => Some(native_bound_func("push", 1, val)),
            "pop" => Some(native_bound_func("pop", 0, val)),
            "get" => Some(native_bound_func("get", 1, val)),
            _ => None,
        },
        _ => None,
    }
}

/// Store a property. Fails if a type object is locked or a typed field can't hold the value.
/// Storing on anything but an object does nothing.
pub fn set_property(val: &Value, key: &str, new_val: Value, _is_this: bool) -> Result<(), String> {
    if let Value::SharedStruct(view) = val {
        return view.set(key, &new_val);
    }
    let Value::Object(obj) = val else {
        return Ok(());
    };
    // Let go of the lock before looking at the new value, which can be this same object.
    let (locked, layout, replaces_method) = {
        let obj = obj.read().unwrap();
        // One object can have its own version of a method of its type.
        let methods = obj.prototype.as_ref().filter(|_| matches!(new_val, Value::Function(_)));
        let method = methods.and_then(|methods| methods.read().unwrap().get_property(key));
        (obj.locked, obj.layout.clone(), matches!(method, Some(Value::Function(_))))
    };
    if locked {
        return Err(format!("can't change '{}' of a type or frozen value", key));
    }
    if let Some(layout) = layout {
        if !replaces_method || layout.field(key).is_some() {
            layout.check_write(key, &new_val)?;
        }
    }
    obj.write().unwrap().set_property(key, new_val, Protection::Writeable);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primitive_to_string_properties_resolve_to_prelude_bytecode() {
        for (value, expected_name) in [
            (Value::Int(1), "__ionvm.prelude.Int.#ToString.to_string"),
            (Value::Float(1.0), "__ionvm.prelude.Float.#ToString.to_string"),
            (Value::Bool(true), "__ionvm.prelude.Bool.#ToString.to_string"),
            (Value::String("value".into()), "__ionvm.prelude.String.#ToString.to_string"),
        ] {
            let Some(Value::Function(function)) = get_property(&value, "to_string", false) else {
                panic!("to_string property must resolve to a function");
            };
            let function = function.read().unwrap();
            assert_eq!(function.name, expected_name);
            assert_eq!(function.fn_type, FunctionType::Regular);
            assert_eq!(function.bound_this.as_ref(), Some(&value));
        }
    }
}
