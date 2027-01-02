//! Types that a bytecode file writes down for its registers, functions, structs and enums.
//!
//! `verify` proves that a function keeps to these types before the VM runs it.

use std::fmt;
use std::sync::Arc;

use crate::lang::types::Value;

/// The type of a register, argument, field or result.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Ty {
    /// Any value. Instructions that take it check the value while the program runs.
    Any,
    Nil,
    Int,
    Float,
    Bool,
    Text,
    /// An array or tuple whose items can be anything. The VM's general arrays don't record an item
    /// type, so an item read from one is `Any`.
    Array,
    IntArray,
    FloatArray,
    /// Numbers that processes share. See `lang::shared`.
    SharedInts,
    SharedFloats,
    SharedBools,
    /// A shared struct of numbers and bools: an index into `Bytecode::layouts`.
    SharedStruct(u32),
    /// A struct or enum: an index into `Bytecode::layouts`.
    Named(u32),
    Fn(Arc<FnSig>),
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FnSig {
    pub params: Vec<Ty>,
    pub ret: Ty,
}

/// The types of one function.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FnTypes {
    pub params: Vec<Ty>,
    pub ret: Ty,
    /// The type of `this`. Only a call through a bound method supplies it.
    pub this: Ty,
    /// One type per register. It holds for the whole function.
    pub registers: Vec<Ty>,
}

impl FnTypes {
    /// The type of this function as a value. A function that needs a typed `this` has none.
    pub fn value_type(&self) -> Ty {
        if self.this != Ty::Any {
            return Ty::Any;
        }
        Ty::Fn(Arc::new(FnSig { params: self.params.clone(), ret: self.ret.clone() }))
    }

    /// Check what a call that the checker couldn't see through is about to pass.
    pub fn check_call(&self, name: &str, this: &Value, args: &[Value]) -> Result<(), String> {
        if args.len() != self.params.len() {
            return Err(format!(
                "'{}' takes {} argument(s), got {}",
                name,
                self.params.len(),
                args.len()
            ));
        }
        if !self.this.admits(this) {
            return Err(format!("'{}' was called without the object it belongs to", name));
        }
        for (i, (want, arg)) in self.params.iter().zip(args).enumerate() {
            if !want.admits(arg) {
                return Err(format!(
                    "argument {} of '{}' must be {}, got {}",
                    i + 1,
                    name,
                    want,
                    describe(arg)
                ));
            }
        }
        Ok(())
    }
}

/// The shape of a struct or enum. Its methods are on the load-time object with the same name.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Layout {
    /// The index of this layout in `Bytecode::layouts`.
    pub id: u32,
    pub name: String,
    pub kind: LayoutKind,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum LayoutKind {
    /// Fields in order.
    Struct(Vec<(String, Ty)>),
    /// Variants, each with its payload types.
    Enum(Vec<(String, Vec<Ty>)>),
}

impl Layout {
    pub fn field(&self, name: &str) -> Option<&Ty> {
        match &self.kind {
            LayoutKind::Struct(fields) => fields.iter().find(|(n, _)| n == name).map(|(_, ty)| ty),
            LayoutKind::Enum(_) => None,
        }
    }

    pub fn variant(&self, name: &str) -> Option<&[Ty]> {
        match &self.kind {
            LayoutKind::Enum(variants) => {
                variants.iter().find(|(n, _)| n == name).map(|(_, payload)| payload.as_slice())
            }
            LayoutKind::Struct(_) => None,
        }
    }

    /// Can a running program store `value` under `name` in an instance?
    pub fn check_write(&self, name: &str, value: &Value) -> Result<(), String> {
        if name.starts_with('@') {
            return Err(format!("can't change '{}' of '{}'", name, self.name));
        }
        match self.field(name) {
            Some(ty) if !ty.admits(value) => Err(format!(
                "field '{}' of '{}' must be {}, got {}",
                name,
                self.name,
                ty,
                describe(value)
            )),
            Some(_) => Ok(()),
            // Layouts are fixed once a program has loaded.
            None => Err(format!("'{}' has no field '{}'", self.name, name)),
        }
    }
}

impl Ty {
    /// Can a value of this type go where `want` is expected without a check?
    pub fn flows_to(&self, want: &Ty) -> bool {
        *want == Ty::Any || self == want
    }

    /// Does this value have this type? Used by `cast` and other checks at run time.
    pub fn admits(&self, value: &Value) -> bool {
        match (self, value) {
            (Ty::Any, _)
            | (Ty::Nil, Value::Nil)
            | (Ty::Int, Value::Int(_))
            | (Ty::Float, Value::Float(_))
            | (Ty::Bool, Value::Bool(_))
            | (Ty::Text, Value::String(_))
            | (Ty::Array, Value::Array(_))
            | (Ty::IntArray, Value::IntArray(_))
            | (Ty::FloatArray, Value::FloatArray(_))
            | (Ty::SharedInts, Value::SharedInts(_))
            | (Ty::SharedFloats, Value::SharedFloats(_))
            | (Ty::SharedBools, Value::SharedBools(_)) => true,
            (Ty::Array, Value::Frozen(items)) => matches!(**items, crate::lang::frozen::Frozen::Values(_)),
            (Ty::IntArray, Value::Frozen(items)) => matches!(**items, crate::lang::frozen::Frozen::Ints(_)),
            (Ty::FloatArray, Value::Frozen(items)) => matches!(**items, crate::lang::frozen::Frozen::Floats(_)),
            (Ty::SharedStruct(id), Value::SharedStruct(view)) => view.shape.layout.id == *id,
            (Ty::Named(id), Value::Object(object)) => {
                object.read().unwrap().layout.as_ref().is_some_and(|layout| layout.id == *id)
            }
            (Ty::Fn(sig), Value::Function(function)) => {
                function.read().unwrap().types.as_ref().is_some_and(|types| {
                    types.this == Ty::Any && types.params == sig.params && types.ret == sig.ret
                })
            }
            _ => false,
        }
    }
}

impl fmt::Display for Ty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Ty::Any => write!(f, "any"),
            Ty::Nil => write!(f, "nil"),
            Ty::Int => write!(f, "int"),
            Ty::Float => write!(f, "float"),
            Ty::Bool => write!(f, "bool"),
            Ty::Text => write!(f, "text"),
            Ty::Array => write!(f, "[any]"),
            Ty::IntArray => write!(f, "[int]"),
            Ty::FloatArray => write!(f, "[float]"),
            Ty::SharedInts => write!(f, "shared [int]"),
            Ty::SharedFloats => write!(f, "shared [float]"),
            Ty::SharedBools => write!(f, "shared [bool]"),
            Ty::SharedStruct(id) => write!(f, "shared type #{id}"),
            Ty::Named(id) => write!(f, "type#{}", id),
            Ty::Fn(sig) => {
                write!(f, "fn(")?;
                for (i, param) in sig.params.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", param)?;
                }
                write!(f, ") -> {}", sig.ret)
            }
        }
    }
}

/// The kind of a value, for error messages.
pub fn describe(value: &Value) -> String {
    match value {
        Value::Nil => "nil".to_string(),
        Value::Int(_) => "int".to_string(),
        Value::Float(_) => "float".to_string(),
        Value::Bool(_) => "bool".to_string(),
        Value::String(_) => "text".to_string(),
        Value::Array(_) => "[any]".to_string(),
        Value::IntArray(_) => "[int]".to_string(),
        Value::FloatArray(_) => "[float]".to_string(),
        Value::SharedInts(_) => "shared [int]".to_string(),
        Value::SharedFloats(_) => "shared [float]".to_string(),
        Value::SharedBools(_) => "shared [bool]".to_string(),
        Value::SharedStruct(view) => format!("shared {}", view.name()),
        Value::Frozen(_) => "frozen array".to_string(),
        Value::Sync(_) => "shared cell or signal".to_string(),
        Value::V4Int(_) | Value::V4Float(_) | Value::V4Bool(_) => "vector".to_string(),
        Value::Function(_) => "function".to_string(),
        Value::Handle(_) => "handle".to_string(),
        Value::Object(object) => match &object.read().unwrap().layout {
            Some(layout) => layout.name.clone(),
            None => "record".to_string(),
        },
    }
}
