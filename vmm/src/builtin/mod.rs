pub mod arithmetic;
pub mod arrays;
pub mod comparisons;
pub mod ffi;
pub mod io;
pub mod logical;
pub mod native;
pub use native as native_lib;
pub mod net;
pub mod properties;

use crate::bytecode::instruction::Bytecode;
use crate::lang::types::{Object, Protection, ValType, Value};
use std::sync::{Arc, RwLock};

pub fn call_native(name: &str, args: &[Value]) -> Option<Value> {
    call_native_with_bytecode(name, args, None)
}

pub fn call_native_with_bytecode(
    name: &str,
    args: &[Value],
    bytecode: Option<&Bytecode>,
) -> Option<Value> {
    if name == "get" {
        if let (Some(bytecode), [array, Value::Int(index)]) = (bytecode, args) {
            let length = match array {
                Value::Array(array) => array.read().ok()?.len(),
                Value::IntArray(array) => array.read().ok()?.len(),
                Value::FloatArray(array) => array.read().ok()?.len(),
                Value::Frozen(items) => items.len(),
                Value::SharedInts(items) | Value::SharedFloats(items) | Value::SharedBools(items) => items.len(),
                _ => return Some(make_result(bytecode, Err(Value::String("not an array".to_string())))),
            };
            let at = *index;
            let index = usize::try_from(*index).ok();
            let value = index.and_then(|index| match array {
                Value::Array(array) => array.read().ok()?.get(index).cloned(),
                Value::IntArray(array) => array.read().ok()?.get(index).copied().map(Value::Int),
                Value::FloatArray(array) => {
                    array.read().ok()?.get(index).copied().map(Value::Float)
                }
                Value::Frozen(items) => items.get(index),
                Value::SharedInts(items) if index < items.len() => Some(Value::Int(items.load(index) as i64)),
                Value::SharedFloats(items) if index < items.len() => {
                    Some(Value::Float(f64::from_bits(items.load(index))))
                }
                Value::SharedBools(items) if index < items.len() => Some(Value::Bool(items.load(index) != 0)),
                _ => None,
            });
            let message = || Value::String(arrays::outside(at, length));
            return Some(make_result(bytecode, value.ok_or_else(message)));
        }
    }

    if name == "int_div" {
        if let (Some(bytecode), [Value::Int(a), Value::Int(b)]) = (bytecode, args) {
            let result = match b {
                0 => Err(Value::String("division by zero".to_string())),
                b => Ok(Value::Int(a.wrapping_div(*b))),
            };
            return Some(make_result(bytecode, result));
        }
    }

    if name == "pop" {
        if let (Some(bytecode), Some(array)) = (bytecode, args.first()) {
            let value = match array {
                Value::Array(array) => array.write().ok()?.pop(),
                Value::IntArray(array) => array.write().ok()?.pop().map(Value::Int),
                Value::FloatArray(array) => array.write().ok()?.pop().map(Value::Float),
                _ => return None,
            };
            return Some(make_option(bytecode, value));
        }
    }

    match name {
        "format" => {
            if args.is_empty() {
                None
            } else {
                let spec = if args.len() >= 2 {
                    match &args[1] {
                        Value::String(s) => s.as_str(),
                        _ => "",
                    }
                } else {
                    ""
                };
                Some(Value::String(crate::lang::format::format_value_with_spec(&args[0], spec)))
            }
        }

        "println" => io::println(args).ok(),
        "print" => io::print(args).ok(),
        "time" => Some(io::time()),
        "len" => {
            if args.is_empty() {
                None
            } else {
                match &args[0] {
                    Value::Array(arr) => Some(Value::Int(arr.read().unwrap().len() as i64)),
                    Value::IntArray(arr) => Some(Value::Int(arr.read().unwrap().len() as i64)),
                    Value::FloatArray(arr) => Some(Value::Int(arr.read().unwrap().len() as i64)),
                    Value::Frozen(items) => Some(Value::Int(items.len() as i64)),
                    Value::SharedInts(items) | Value::SharedFloats(items) | Value::SharedBools(items) => {
                        Some(Value::Int(items.len() as i64))
                    }
                    Value::String(s) => Some(Value::Int(s.len() as i64)),
                    _ => None,
                }
            }

        }
        "pop" => {
            if !args.is_empty() {
                if let Value::Array(arr) = &args[0] {
                    arr.write().unwrap().pop()
                } else {
                    None
                }
            } else {
                None
            }
        }
        "freeze" => match args {
            // A `Result`, as `get` gives one: `Ok(frozen)`, or `Err(reason)` for what can't be frozen.
            [value] => {
                let frozen = crate::lang::frozen::freeze(value);
                match (bytecode, frozen) {
                    (Some(bytecode), frozen) => Some(make_result(bytecode, frozen.map_err(Value::String))),
                    (None, frozen) => frozen.ok(),
                }
            }
            _ => None,
        },
        "thaw" => match args {
            [value] => crate::lang::frozen::thaw(value).ok(),
            _ => None,
        },
        // Module-level statics: set once by the program's start-up code, read by everyone.
        "static_init" => match args {
            [Value::String(name), value] => {
                crate::lang::statics::init(program_key(bytecode), name, value).ok().map(|_| Value::Nil)
            }
            _ => None,
        },
        // Outside a process (a plain call) there is no instance to keep: a fresh copy each time.
        // A process reaches its own instance through `Process::static_instance`.
        "static_get" => match args {
            [Value::String(name)] => crate::lang::statics::get(program_key(bytecode), name),
            _ => None,
        },
        "static_get_frozen" => match args {
            [Value::String(name)] => crate::lang::statics::get_frozen(program_key(bytecode), name),
            _ => None,
        },
        "is_frozen" => match args {
            [value] => Some(Value::Bool(crate::lang::frozen::is_frozen(value))),
            _ => None,
        },
        "tcp_listen" => net::tcp_listen(args).ok(),
        "tcp_accept" => net::tcp_accept(args).ok(),
        "tcp_recv" => net::tcp_recv(args).ok(),
        "tcp_send" => net::tcp_send(args).ok(),
        "tcp_close" => net::tcp_close(args).ok(),
        _ => match bytecode {
            Some(bytecode) => ffi::call_ffi_with_bytecode(name, args, bytecode),
            None => ffi::call_ffi(name, args),
        },
    }
}

/// Which loaded program a call belongs to, for the table of statics.
pub(crate) fn program_key(bytecode: Option<&Bytecode>) -> usize {
    bytecode.map_or(0, |bytecode| bytecode as *const Bytecode as usize)
}

pub fn get_native_return_type(name: &str) -> Option<ValType> {
    match name {
        "time" => Some(ValType::Float),
        "print" | "println" => Some(ValType::Unknown),
        "tcp_listen" | "tcp_accept" | "tcp_send" | "tcp_close" => Some(ValType::Int),
        "tcp_recv" => Some(ValType::String),
        _ => ffi::get_ffi_return_type(name).map(|t| match t {
            vm_ffi::FfiType::Float => ValType::Float,
            vm_ffi::FfiType::Int => ValType::Int,
            vm_ffi::FfiType::Boolean => ValType::Bool,
            vm_ffi::FfiType::String => ValType::String,
            vm_ffi::FfiType::Array => ValType::Array,
            vm_ffi::FfiType::Object => ValType::Object,
            _ => ValType::Unknown,
        }),
    }
}

/// What `__fail(error)` ends the process with, after the name of the function. The compiler calls
/// it where an error reaches the top of `main`.
pub fn fail_message(args: &[Value]) -> String {
    match args {
        [error] => crate::lang::format::format_value_with_spec(error, ""),
        _ => "'__fail' takes an error".to_string(),
    }
}

pub fn make_option(bytecode: &Bytecode, value: Option<Value>) -> Value {
    let (variant, payload) = match value {
        Some(value) => ("some", Some(value)),
        None => ("none", None),
    };
    let prototype = bytecode
        .object_inits
        .iter()
        .find(|(name, _)| name == "__ionvm.prelude.Option" || name.ends_with(".Option"))
        .map(|(_, prototype)| Arc::clone(prototype));
    let type_name = prototype
        .as_ref()
        .and_then(|prototype| prototype.read().ok()?.get_property("@"))
        .and_then(|tag| match tag {
            Value::String(name) => Some(name),
            _ => None,
        })
        .unwrap_or_else(|| "__ionvm.prelude.Option".to_string());
    let layout = bytecode.layout(&type_name).cloned();
    let mut object = Object::new(prototype);
    object.set_property("@", Value::String(type_name), Protection::Readonly);
    object.set_property("@@", Value::String(variant.to_string()), Protection::Readonly);
    if let Some(payload) = payload {
        object.set_property("@payload_0", payload.clone(), Protection::Writeable);
        object.set_property("0", payload, Protection::Writeable);
    }
    if let Some(layout) = &layout {
        object.attach_layout(layout);
    }
    Value::Object(Arc::new(RwLock::new(object)))
}

pub fn make_result(bytecode: &Bytecode, result: Result<Value, Value>) -> Value {
    let (variant, payload) = match result {
        Ok(value) => ("ok", value),
        Err(error) => ("err", error),
    };
    let prototype = bytecode
        .object_inits
        .iter()
        .find(|(name, _)| name == "__ionvm.prelude.Result" || name.ends_with(".Result"))
        .map(|(_, prototype)| Arc::clone(prototype));
    let type_name = prototype
        .as_ref()
        .and_then(|prototype| prototype.read().ok()?.get_property("@"))
        .and_then(|tag| match tag {
            Value::String(name) => Some(name),
            _ => None,
        })
        .unwrap_or_else(|| "__ionvm.prelude.Result".to_string());
    let layout = bytecode.layout(&type_name).cloned();
    let mut object = Object::new(prototype);
    object.set_property("@", Value::String(type_name), Protection::Readonly);
    object.set_property("@@", Value::String(variant.to_string()), Protection::Readonly);
    object.set_property("@payload_0", payload.clone(), Protection::Writeable);
    object.set_property("0", payload, Protection::Writeable);
    if let Some(layout) = &layout {
        object.attach_layout(layout);
    }
    Value::Object(Arc::new(RwLock::new(object)))
}
