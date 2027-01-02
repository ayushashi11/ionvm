use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use crate::bytecode::instruction::Instruction;
use crate::bytecode::types::{FnTypes, Layout, LayoutKind};
use crate::lang::shared::Shared;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Protection {
    Writeable,
    Readonly,
    ThisWriteable,
    ThisReadonly,
    Private,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Property {
    pub value: Value,
    pub protection: Protection,
}

#[derive(Clone, Debug)]
pub struct Object {
    pub prototype: Option<Arc<RwLock<Object>>>,
    pub properties: HashMap<String, Property>,
    pub indexed: Vec<Option<Property>>,
    /// The struct or enum this is an instance of, in a typed program.
    pub layout: Option<Arc<Layout>>,
    /// A type object of a typed program can't be changed once the program has loaded.
    pub locked: bool,
    /// Made by `freeze`: locked like a type object, but a value, so native code may copy it in.
    pub frozen: bool,
}

impl PartialEq for Object {
    fn eq(&self, other: &Self) -> bool {
        let proto_eq = match (&self.prototype, &other.prototype) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        proto_eq && self.properties == other.properties && self.indexed == other.indexed
    }
}

impl Object {
    pub fn new(prototype: Option<Arc<RwLock<Object>>>) -> Self {
        Object {
            prototype,
            properties: HashMap::new(),
            indexed: Vec::new(),
            layout: None,
            locked: false,
            frozen: false,
        }
    }

    /// Mark this object as an instance of `layout`, if it holds everything the layout promises.
    pub fn attach_layout(&mut self, layout: &Arc<Layout>) -> bool {
        let holds = match &layout.kind {
            LayoutKind::Struct(fields) => fields.iter().all(|(name, ty)| {
                self.properties.get(name).is_some_and(|property| ty.admits(&property.value))
            }),
            LayoutKind::Enum(_) => match self.properties.get("@@").map(|property| &property.value) {
                Some(Value::String(variant)) => layout.variant(variant).is_some_and(|payload| {
                    payload.iter().enumerate().all(|(i, ty)| {
                        self.properties
                            .get(&format!("@payload_{}", i))
                            .is_some_and(|property| ty.admits(&property.value))
                    })
                }),
                _ => false,
            },
        };
        if holds {
            self.layout = Some(Arc::clone(layout));
        }
        holds
    }

    pub fn get_property(&self, name: &str) -> Option<Value> {
        if let Some(idx) = parse_numeric_key(name) {
            if idx < self.indexed.len() {
                if let Some(Some(prop)) = self.indexed.get(idx) {
                    return Some(prop.value.clone());
                }
            }
        }
        if let Some(prop) = self.properties.get(name) {
            return Some(prop.value.clone());
        }
        if let Some(proto) = &self.prototype {
            return proto.read().unwrap().get_property(name);
        }
        None
    }

    pub fn set_property(&mut self, name: &str, value: Value, protection: Protection) {
        if let Some(idx) = parse_numeric_key(name) {
            if idx >= self.indexed.len() {
                self.indexed.resize(idx + 1, None);
            }
            self.indexed[idx] = Some(Property { value, protection });
            return;
        }
        self.properties.insert(name.to_string(), Property { value, protection });
    }
}

pub fn parse_numeric_key(key: &str) -> Option<usize> {
    if key.is_empty() {
        return None;
    }
    let mut idx: usize = 0;
    for b in key.bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
        idx = idx.checked_mul(10)?.checked_add((b - b'0') as usize)?;
    }
    Some(idx)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ValType {
    Unknown,
    Int,
    Float,
    Bool,
    String,
    Object,
    Array,
    IntArray,
    FloatArray,
    V4Int,
    V4Float,
    V4Bool,
}

#[derive(Clone, PartialEq, Debug)]
pub enum FunctionType {
    Regular,
    Native,
    Ffi(String),
    Closure,
}

pub type NativeJitFn = unsafe extern "C" fn(registers: *mut Value, self_value: *mut Value, args: *const Value, env: *mut Value, out_res: *mut Value);

#[derive(Clone, Debug)]
pub struct Function {
    pub name: String,
    pub instructions: Vec<Instruction>,
    pub register_count: usize,
    pub argument_count: usize,
    pub return_type: Option<ValType>,
    pub bound_this: Option<Value>,
    pub fn_type: FunctionType,
    pub call_counter: usize,
    pub jit_compiled_fn: Option<NativeJitFn>,
    pub closure_env: Option<Arc<RwLock<Vec<Value>>>>,
    /// The types the load-time checker proved. `None` for native functions and files without types.
    pub types: Option<Arc<FnTypes>>,
}

impl PartialEq for Function {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.instructions == other.instructions
            && self.register_count == other.register_count
            && self.argument_count == other.argument_count
            && self.return_type == other.return_type
            && self.bound_this == other.bound_this
            && self.fn_type == other.fn_type
            && self.types == other.types
            && match (&self.closure_env, &other.closure_env) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b) || *a.read().unwrap() == *b.read().unwrap(),
                _ => false,
            }
    }
}

impl Function {
    pub fn new(
        name: String,
        instructions: Vec<Instruction>,
        register_count: usize,
        argument_count: usize,
        fn_type: FunctionType,
    ) -> Self {
        Function {
            name,
            instructions,
            register_count,
            argument_count,
            return_type: None,
            bound_this: None,
            fn_type,
            call_counter: 0,
            jit_compiled_fn: None,
            closure_env: None,
            types: None,
        }
    }

    pub fn with_return_type(mut self, ret: ValType) -> Self {
        self.return_type = Some(ret);
        self
    }
}


pub use crate::lang::matcher::{ArrayPattern, ListSegment, Pattern};

#[repr(C, u8)]
#[derive(Clone, Debug)]
pub enum Value {
    Int(i64) = 0,
    Float(f64) = 1,
    Bool(bool) = 2,
    String(String) = 3,
    Object(Arc<RwLock<Object>>) = 4,
    Function(Arc<RwLock<Function>>) = 5,
    Nil = 6,
    Array(Arc<RwLock<Vec<Value>>>) = 7,
    IntArray(Arc<RwLock<Vec<i64>>>) = 8,
    FloatArray(Arc<RwLock<Vec<f64>>>) = 9,
    V4Int([i64; 4]) = 10,
    V4Float([f64; 4]) = 11,
    V4Bool([bool; 4]) = 12,
    SharedInts(Shared) = 13,
    SharedFloats(Shared) = 14,
    /// Something outside the VM, such as a plugin's file or socket. See `lang::handle`.
    Handle(Arc<crate::lang::handle::Handle>) = 15,
    /// Bools that processes share, as words of 0 and 1.
    SharedBools(Shared) = 16,
    /// A struct whose fields are numbers, bools and structs of them, shared: one word per number
    /// or bool, in the layout's order. Also a struct inside one, which shares its block.
    SharedStruct(crate::lang::shared::SharedView) = 17,
    /// An array that nothing can change, made by `freeze`. Every process can hold it without a copy.
    Frozen(Arc<crate::lang::frozen::Frozen>) = 18,
    /// A shared cell, a signal, a claim or a write guard: see `lang::sync`. Shared, never copied.
    Sync(Arc<crate::lang::sync::Sync>) = 19,
}


type Items = Arc<RwLock<Vec<Value>>>;

/// Do two arrays hold equal items? Pairs that were already met count as equal, so this also ends for
/// an array that contains itself. Nested arrays wait in a list, so depth can't overflow the stack.
fn equal_items(left: &Items, right: &Items) -> bool {
    let mut met = HashSet::new();
    let mut waiting = vec![(Arc::clone(left), Arc::clone(right))];
    while let Some((left, right)) = waiting.pop() {
        if Arc::ptr_eq(&left, &right) || !met.insert((Arc::as_ptr(&left) as usize, Arc::as_ptr(&right) as usize)) {
            continue;
        }
        let (left, right) = (left.read().unwrap(), right.read().unwrap());
        let same = left.len() == right.len()
            && left.iter().zip(right.iter()).all(|pair| match pair {
                (Value::Array(left), Value::Array(right)) => {
                    waiting.push((Arc::clone(left), Arc::clone(right)));
                    true
                }
                (left, right) => left.eql(right),
            });
        if !same {
            return false;
        }
    }
    true
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        self.eql(other)
    }
}

impl Value {
    pub fn eql(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Float(a), Value::Float(b)) => a == b,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::String(a), Value::String(b)) => crate::vm::simd::simd_str_eq(a, b),
            (Value::Object(a), Value::Object(b)) => Arc::ptr_eq(a, b),
            (Value::Function(a), Value::Function(b)) => Arc::ptr_eq(a, b),
            (Value::Array(a), Value::Array(b)) => Arc::ptr_eq(a, b) || equal_items(a, b),
            (Value::IntArray(a), Value::IntArray(b)) => Arc::ptr_eq(a, b) || *a.read().unwrap() == *b.read().unwrap(),
            (Value::FloatArray(a), Value::FloatArray(b)) => Arc::ptr_eq(a, b) || *a.read().unwrap() == *b.read().unwrap(),
            (Value::V4Int(a), Value::V4Int(b)) => a == b,
            (Value::V4Float(a), Value::V4Float(b)) => a == b,
            (Value::V4Bool(a), Value::V4Bool(b)) => a == b,
            (Value::SharedInts(a), Value::SharedInts(b)) | (Value::SharedFloats(a), Value::SharedFloats(b)) => a.is(b),
            (Value::SharedBools(a), Value::SharedBools(b))  => a.is(b),
            (Value::SharedStruct(a), Value::SharedStruct(b)) => a.is(b),
            (Value::Frozen(a), Value::Frozen(b)) => Arc::ptr_eq(a, b) || a.same(b),
            (Value::Sync(a), Value::Sync(b)) => Arc::ptr_eq(a, b),
            (Value::Handle(a), Value::Handle(b)) => a.slot == b.slot && a.generation == b.generation,
            (Value::Nil, Value::Nil) => true,
            _ => false,
        }
    }

    pub fn to_str(&self) -> String {
        match self {
            Value::String(s) => s.clone(),
            Value::Int(i) => i.to_string(),
            Value::Float(f) => f.to_string(),
            Value::Bool(b) => if *b { "true".to_string() } else { "false".to_string() },
            Value::Nil => "nil".to_string(),
            Value::Object(_) => "[Object]".to_string(),
            Value::Function(f) => format!("[Function {}]", f.read().unwrap().name),
            Value::Array(a) => format!("[Array len={}]", a.read().unwrap().len()),
            Value::IntArray(a) => format!("[IntArray len={}]", a.read().unwrap().len()),
            Value::FloatArray(a) => format!("[FloatArray len={}]", a.read().unwrap().len()),
            Value::V4Int(v) => format!("[V4Int {:?}]", v),
            Value::V4Float(v) => format!("[V4Float {:?}]", v),
            Value::V4Bool(v) => format!("[V4Bool {:?}]", v),
            Value::SharedInts(a) | Value::SharedFloats(a) => format!("[Shared len={}]", a.len()),
            Value::Handle(h) => format!("[Handle {}]", h.slot),
            Value::SharedBools(a) => format!("[Shared len={}]", a.len()),
            Value::SharedStruct(view) => format!("[Shared {}]", view.name()),
            Value::Frozen(items) => format!("[Frozen len={}]", items.len()),
            Value::Sync(_) => "[Shared cell or signal]".to_string(),
        }
    }
}
