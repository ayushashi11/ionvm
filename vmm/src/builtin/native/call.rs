//! One call of a plugin function: turning values into C and back, and what the host table offers
//! while the call runs.

use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_void, CStr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use super::abi::*;
use crate::lang::handle::{self, Handle};
use crate::bytecode::types::LayoutKind;
use crate::lang::types::{Object, Property, Protection, Value};

/// Who is calling, so that a plugin can call back into the program.
pub trait Site {
    fn pid(&self) -> usize;
    fn call_function(&mut self, name: &str, args: Vec<Value>) -> Result<Value, String>;
    fn call_value(&mut self, function: &Value, args: Vec<Value>) -> Result<Value, String>;
}

const MAX_DEPTH: usize = 1000;

static CALLS: AtomicU64 = AtomicU64::new(1);

/// Everything a call owns. The pointers handed to C point into these and stay put until the call
/// ends, because nothing here is changed in place once it is made.
pub struct Call<'a> {
    pub site: &'a mut dyn Site,
    /// A number no other call has, so that an object or function handle only works in its call.
    id: u64,
    texts: Vec<Vec<u8>>,
    ints: Vec<Vec<i64>>,
    floats: Vec<Vec<f64>>,
    values: Vec<Vec<IonValue>>,
    names: Vec<Vec<IonText>>,
    /// Start and length of every buffer above, so that a result can be checked to be one of ours.
    ours: HashSet<(usize, usize)>,
    /// VM objects and functions passed to the plugin or read through it, by handle slot.
    objects: Vec<Value>,
    /// Plugin resources the call has seen: passed in or made.
    handles: HashMap<IonHandle, Arc<Handle>>,
    pub error: Option<String>,
}

impl<'a> Call<'a> {
    pub fn new(site: &'a mut dyn Site) -> Self {
        Call {
            site,
            id: CALLS.fetch_add(1, Ordering::Relaxed),
            texts: Vec::new(),
            ints: Vec::new(),
            floats: Vec::new(),
            values: Vec::new(),
            names: Vec::new(),
            ours: HashSet::new(),
            objects: Vec::new(),
            handles: HashMap::new(),
            error: None,
        }
    }

    fn text(&mut self, bytes: &[u8]) -> IonText {
        let mut owned = Vec::with_capacity(bytes.len() + 1);
        owned.extend_from_slice(bytes);
        owned.push(0);
        let text = IonText { ptr: owned.as_ptr() as *const c_char, len: bytes.len() };
        self.ours.insert((text.ptr as usize, text.len));
        self.texts.push(owned);
        text
    }

    fn text_value(&mut self, bytes: &[u8]) -> IonValue {
        IonValue { kind: ION_TEXT, _reserved: 0, value: IonPayload { text: self.text(bytes) } }
    }

    fn ints_value(&mut self, items: Vec<i64>) -> IonValue {
        let ints = IonInts { ptr: items.as_ptr(), len: items.len() };
        self.ours.insert((ints.ptr as usize, ints.len));
        self.ints.push(items);
        IonValue { kind: ION_INTS, _reserved: 0, value: IonPayload { ints } }
    }

    fn floats_value(&mut self, items: Vec<f64>) -> IonValue {
        let floats = IonFloats { ptr: items.as_ptr(), len: items.len() };
        self.ours.insert((floats.ptr as usize, floats.len));
        self.floats.push(items);
        IonValue { kind: ION_FLOATS, _reserved: 0, value: IonPayload { floats } }
    }

    fn list_value(&mut self, items: Vec<IonValue>) -> IonValue {
        let list = IonList { items: items.as_ptr(), len: items.len() };
        self.ours.insert((list.items as usize, list.len));
        self.values.push(items);
        IonValue { kind: ION_LIST, _reserved: 0, value: IonPayload { list } }
    }

    fn record_value(&mut self, name: &[u8], fields: Vec<IonText>, values: Vec<IonValue>) -> IonValue {
        let name = self.text(name);
        let record = IonRecord { name, fields: fields.as_ptr(), values: values.as_ptr(), len: values.len() };
        self.ours.insert((record.fields as usize, record.len));
        self.ours.insert((record.values as usize, record.len));
        self.names.push(fields);
        self.values.push(values);
        IonValue { kind: ION_RECORD, _reserved: 0, value: IonPayload { record } }
    }

    fn by_handle(&mut self, kind: u32, value: Value) -> IonValue {
        self.objects.push(value);
        IonValue::handle(kind, IonHandle { slot: (self.objects.len() - 1) as u64, generation: self.id })
    }

    /// The C form of a value, for a parameter of kind `want`.
    pub fn arg(&mut self, value: &Value, want: u32) -> Result<IonValue, String> {
        if want == ION_OBJECT {
            return match value {
                Value::Object(_) | Value::Array(_) | Value::IntArray(_) | Value::FloatArray(_) => {
                    Ok(self.by_handle(ION_OBJECT, value.clone()))
                }
                _ => Err(crate::bytecode::types::describe(value)),
            };
        }
        let converted = self.copy(value, MAX_DEPTH)?;
        if want == ION_ANY || want == converted.kind {
            Ok(converted)
        } else {
            Err(crate::bytecode::types::describe(value))
        }
    }

    /// A value as a copy: lists and records rather than handles.
    fn copy(&mut self, value: &Value, depth: usize) -> Result<IonValue, String> {
        if depth == 0 {
            return Err("a value nested too deep, or that contains itself".to_string());
        }
        Ok(match value {
            Value::Nil => IonValue::nil(),
            Value::Int(i) => IonValue::int(*i),
            Value::Float(f) => IonValue::float(*f),
            Value::Bool(b) => IonValue::bool(*b),
            Value::String(text) => self.text_value(text.as_bytes()),
            Value::IntArray(items) => self.ints_value(items.read().unwrap().clone()),
            Value::FloatArray(items) => self.floats_value(items.read().unwrap().clone()),
            Value::SharedInts(items) => self.ints_value((0..items.len()).map(|i| items.load(i) as i64).collect()),
            Value::SharedFloats(items) => {
                self.floats_value((0..items.len()).map(|i| f64::from_bits(items.load(i))).collect())
            }
            Value::SharedBools(items) => {
                let items = (0..items.len()).map(|i| IonValue::bool(items.load(i) != 0)).collect();
                self.list_value(items)
            }
            Value::SharedStruct(view) => {
                let fields = view.fields();
                let names = fields.iter().map(|(name, _)| self.text(name.as_bytes())).collect();
                let values = fields.iter().map(|(_, value)| self.copy(value, depth - 1)).collect::<Result<_, _>>()?;
                self.record_value(view.name().as_bytes(), names, values)
            }
            Value::V4Int(items) => self.ints_value(items.to_vec()),
            Value::V4Float(items) => self.floats_value(items.to_vec()),
            Value::V4Bool(items) => {
                let items = items.iter().map(|&b| IonValue::bool(b)).collect();
                self.list_value(items)
            }
            Value::Frozen(items) => {
                let items = items.to_values();
                let items = items.iter().map(|item| self.copy(item, depth - 1)).collect::<Result<_, _>>()?;
                self.list_value(items)
            }
            Value::Array(items) => {
                let items = items.read().unwrap().clone();
                let items = items.iter().map(|item| self.copy(item, depth - 1)).collect::<Result<_, _>>()?;
                self.list_value(items)
            }
            Value::Object(object) => {
                let (name, fields) = {
                    let object = object.read().unwrap();
                    let variant = match object.properties.get("@@").map(|p| &p.value) {
                        Some(Value::String(variant)) => Some(variant.clone()),
                        _ => None,
                    };
                    let name = variant
                        .or_else(|| object.layout.as_ref().map(|layout| layout.name.clone()))
                        .unwrap_or_default();
                    let mut fields: Vec<(String, Value)> = match object.layout.as_ref().map(|l| &l.kind) {
                        Some(LayoutKind::Struct(declared)) => declared
                            .iter()
                            .filter_map(|(name, _)| Some((name.clone(), object.properties.get(name)?.value.clone())))
                            .collect(),
                        _ => {
                            let mut fields: Vec<_> = object
                                .properties
                                .iter()
                                .filter(|(name, _)| !name.starts_with('@'))
                                .map(|(name, p)| (name.clone(), p.value.clone()))
                                .collect();
                            fields.sort_by(|a, b| a.0.cmp(&b.0));
                            fields
                        }
                    };
                    for (i, item) in object.indexed.iter().enumerate() {
                        if let Some(item) = item {
                            if !fields.iter().any(|(name, _)| name == &i.to_string()) {
                                fields.push((i.to_string(), item.value.clone()));
                            }
                        }
                    }
                    (name, fields)
                };
                let mut names = Vec::with_capacity(fields.len());
                let mut values = Vec::with_capacity(fields.len());
                for (field, value) in &fields {
                    names.push(self.text(field.as_bytes()));
                    values.push(self.copy(value, depth - 1)?);
                }
                self.record_value(name.as_bytes(), names, values)
            }
            Value::Function(_) => self.by_handle(ION_FUNCTION, value.clone()),
            Value::Sync(_) => return Err("a shared cell or signal can't go to a plugin".to_string()),
            Value::Handle(h) => {
                let key = IonHandle { slot: h.slot, generation: h.generation };
                self.handles.insert(key, Arc::clone(h));
                IonValue::handle(ION_HANDLE, key)
            }
        })
    }

    fn is_ours(&self, ptr: usize, len: usize) -> bool {
        len == 0 || self.ours.contains(&(ptr, len))
    }

    /// The VM value of what a plugin gave back. Only buffers this call made are accepted.
    pub fn value(&self, value: &IonValue, depth: usize) -> Result<Value, String> {
        if depth == 0 {
            return Err("a value nested too deep".to_string());
        }
        let foreign = || "a value the host didn't make: build texts, arrays, lists and records with the host".to_string();
        unsafe {
            Ok(match value.kind {
                ION_NIL => Value::Nil,
                ION_INT => Value::Int(value.value.i),
                ION_FLOAT => Value::Float(value.value.f),
                ION_BOOL => Value::Bool(value.value.b != 0),
                ION_TEXT => {
                    let text = value.value.text;
                    if !self.is_ours(text.ptr as usize, text.len) {
                        return Err(foreign());
                    }
                    Value::String(String::from_utf8_lossy(slice(text.ptr as *const u8, text.len)).into_owned())
                }
                ION_INTS => {
                    let ints = value.value.ints;
                    if !self.is_ours(ints.ptr as usize, ints.len) {
                        return Err(foreign());
                    }
                    Value::IntArray(Arc::new(RwLock::new(slice(ints.ptr, ints.len).to_vec())))
                }
                ION_FLOATS => {
                    let floats = value.value.floats;
                    if !self.is_ours(floats.ptr as usize, floats.len) {
                        return Err(foreign());
                    }
                    Value::FloatArray(Arc::new(RwLock::new(slice(floats.ptr, floats.len).to_vec())))
                }
                ION_LIST => {
                    let list = value.value.list;
                    if !self.is_ours(list.items as usize, list.len) {
                        return Err(foreign());
                    }
                    let items = slice(list.items, list.len)
                        .iter()
                        .map(|item| self.value(item, depth - 1))
                        .collect::<Result<_, _>>()?;
                    Value::Array(Arc::new(RwLock::new(items)))
                }
                ION_RECORD => {
                    let record = value.value.record;
                    if !self.is_ours(record.fields as usize, record.len)
                        || !self.is_ours(record.values as usize, record.len)
                        || !self.is_ours(record.name.ptr as usize, record.name.len)
                    {
                        return Err(foreign());
                    }
                    let mut object = Object::new(None);
                    for (name, value) in slice(record.fields, record.len).iter().zip(slice(record.values, record.len)) {
                        let name = String::from_utf8_lossy(slice(name.ptr as *const u8, name.len)).into_owned();
                        object.set_property(&name, self.value(value, depth - 1)?, Protection::Writeable);
                    }
                    Value::Object(Arc::new(RwLock::new(object)))
                }
                ION_OBJECT | ION_FUNCTION => self.object(value)?.clone(),
                ION_HANDLE => {
                    let key = value.value.handle;
                    match self.handles.get(&key) {
                        Some(h) => Value::Handle(Arc::clone(h)),
                        None => return Err("a handle that wasn't passed to or made in this call".to_string()),
                    }
                }
                kind => return Err(format!("a value of unknown kind {kind}")),
            })
        }
    }

    /// The VM object or function behind a handle of this call.
    fn object(&self, value: &IonValue) -> Result<&Value, String> {
        if value.kind != ION_OBJECT && value.kind != ION_FUNCTION {
            return Err(format!("{} is not an object", kind_name(value.kind)));
        }
        let handle = unsafe { value.value.handle };
        if handle.generation != self.id {
            return Err("an object handle from another call".to_string());
        }
        self.objects.get(handle.slot as usize).ok_or_else(|| "an object handle that was never made".to_string())
    }

    fn resource_handle(&self, value: &IonValue) -> Option<&Arc<Handle>> {
        if value.kind != ION_HANDLE {
            return None;
        }
        self.handles.get(unsafe { &value.value.handle })
    }
}

unsafe fn slice<'b, T>(ptr: *const T, len: usize) -> &'b [T] {
    if len == 0 { &[] } else { unsafe { std::slice::from_raw_parts(ptr, len) } }
}

unsafe fn call<'b>(call: *mut IonCall) -> &'b mut Call<'b> {
    unsafe { &mut *(call as *mut Call<'b>) }
}

unsafe fn name(text: *const c_char) -> Option<String> {
    if text.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(text) }.to_str().ok().map(str::to_string)
}

/// Record why a host function refused, so that a plugin that ignores the refusal still fails.
fn refuse(call: &mut Call, message: String) -> i32 {
    if call.error.is_none() {
        call.error = Some(message);
    }
    1
}

pub(super) unsafe extern "C" fn host_text(c: *mut IonCall, ptr: *const c_char, len: usize, out: *mut IonValue) -> i32 {
    let c = unsafe { call(c) };
    let bytes = unsafe { slice(ptr as *const u8, len) };
    if std::str::from_utf8(bytes).is_err() {
        return refuse(c, "a plugin made a text that isn't valid UTF-8".to_string());
    }
    unsafe { *out = c.text_value(bytes) };
    0
}

pub(super) unsafe extern "C" fn host_ints(c: *mut IonCall, ptr: *const i64, len: usize, out: *mut IonValue) -> i32 {
    let c = unsafe { call(c) };
    unsafe { *out = c.ints_value(slice(ptr, len).to_vec()) };
    0
}

pub(super) unsafe extern "C" fn host_floats(c: *mut IonCall, ptr: *const f64, len: usize, out: *mut IonValue) -> i32 {
    let c = unsafe { call(c) };
    unsafe { *out = c.floats_value(slice(ptr, len).to_vec()) };
    0
}

pub(super) unsafe extern "C" fn host_list(c: *mut IonCall, items: *const IonValue, len: usize, out: *mut IonValue) -> i32 {
    let c = unsafe { call(c) };
    let items = unsafe { slice(items, len) }.to_vec();
    unsafe { *out = c.list_value(items) };
    0
}

pub(super) unsafe extern "C" fn host_record(
    c: *mut IonCall,
    record_name: *const c_char,
    fields: *const *const c_char,
    values: *const IonValue,
    len: usize,
    out: *mut IonValue,
) -> i32 {
    let c = unsafe { call(c) };
    let record_name = unsafe { name(record_name) }.unwrap_or_default();
    let mut names = Vec::with_capacity(len);
    for &field in unsafe { slice(fields, len) } {
        match unsafe { name(field) } {
            Some(field) => names.push(c.text(field.as_bytes())),
            None => return refuse(c, "a record field name that is missing or isn't UTF-8".to_string()),
        }
    }
    let values = unsafe { slice(values, len) }.to_vec();
    unsafe { *out = c.record_value(record_name.as_bytes(), names, values) };
    0
}

pub(super) unsafe extern "C" fn host_handle(c: *mut IonCall, kind: u32, resource: *mut c_void, out: *mut IonValue) -> i32 {
    let c = unsafe { call(c) };
    match handle::make(c.site.pid(), kind, resource) {
        Some(h) => {
            let key = IonHandle { slot: h.slot, generation: h.generation };
            c.handles.insert(key, h);
            unsafe { *out = IonValue::handle(ION_HANDLE, key) };
            0
        }
        None => refuse(c, format!("a plugin made a handle of kind {kind}, which doesn't exist")),
    }
}

pub(super) unsafe extern "C" fn host_resource(
    c: *mut IonCall,
    kind: u32,
    value: *const IonValue,
    resource: *mut *mut c_void,
) -> i32 {
    let c = unsafe { call(c) };
    let value = unsafe { &*value };
    let wanted = handle::kind_name(kind).unwrap_or_else(|| "unknown".to_string());
    let Some(h) = c.resource_handle(value) else {
        return refuse(c, format!("expected a {wanted} handle, got {}", kind_name(value.kind)));
    };
    match handle::resource(c.site.pid(), kind, h) {
        Some(ptr) => {
            unsafe { *resource = ptr };
            0
        }
        None => refuse(c, format!("a {wanted} handle that is closed, of another kind, or owned by another process")),
    }
}

pub(super) unsafe extern "C" fn host_close(c: *mut IonCall, value: *const IonValue) -> i32 {
    let c = unsafe { call(c) };
    let value = unsafe { &*value };
    let Some(h) = c.resource_handle(value).cloned() else {
        return refuse(c, format!("expected a handle to close, got {}", kind_name(value.kind)));
    };
    if handle::close(c.site.pid(), &h) { 0 } else { refuse(c, "a handle that is already closed or not owned".to_string()) }
}

pub(super) unsafe extern "C" fn host_field(c: *mut IonCall, object: *const IonValue, field: *const c_char, out: *mut IonValue) -> i32 {
    let c = unsafe { call(c) };
    let Some(field) = (unsafe { name(field) }) else { return refuse(c, "a field name that isn't UTF-8".to_string()) };
    let value = match c.object(unsafe { &*object }) {
        Ok(Value::Object(object)) => object.read().unwrap().get_property(&field),
        Ok(other) => return refuse(c, format!("{} has no fields", crate::bytecode::types::describe(other))),
        Err(message) => return refuse(c, message),
    };
    let Some(value) = value else { return refuse(c, format!("no field '{field}'")) };
    match c.copy(&value, MAX_DEPTH) {
        Ok(value) => {
            unsafe { *out = value };
            0
        }
        Err(message) => refuse(c, message),
    }
}

/// Can the calling process change this object? Objects are copied between processes, so every
/// object a call can reach belongs to its process, except the types of the program.
fn owned(object: &Object) -> bool {
    !object.locked
}

pub(super) unsafe extern "C" fn host_set_field(
    c: *mut IonCall,
    object: *const IonValue,
    field: *const c_char,
    value: *const IonValue,
) -> i32 {
    let c = unsafe { call(c) };
    let Some(field) = (unsafe { name(field) }) else { return refuse(c, "a field name that isn't UTF-8".to_string()) };
    let new = match c.value(unsafe { &*value }, MAX_DEPTH) {
        Ok(new) => new,
        Err(message) => return refuse(c, message),
    };
    let target = match c.object(unsafe { &*object }) {
        Ok(Value::Object(object)) => Arc::clone(object),
        Ok(other) => return refuse(c, format!("{} has no fields", crate::bytecode::types::describe(other))),
        Err(message) => return refuse(c, message),
    };
    let mut target = target.write().unwrap();
    if !owned(&target) {
        return refuse(c, "a plugin tried to change a type of the program".to_string());
    }
    if let Some(layout) = &target.layout {
        if let LayoutKind::Struct(fields) = &layout.kind {
            match fields.iter().find(|(name, _)| *name == field) {
                Some((_, ty)) if ty.admits(&new) => {}
                Some((_, ty)) => {
                    return refuse(c, format!("field '{field}' holds {ty}, not {}", crate::bytecode::types::describe(&new)));
                }
                None => return refuse(c, format!("{} has no field '{field}'", layout.name)),
            }
        } else {
            return refuse(c, "an enum value can't be changed".to_string());
        }
    }
    if target.properties.get(&field).is_some_and(|p: &Property| p.protection == Protection::Readonly) {
        return refuse(c, format!("field '{field}' can't be changed"));
    }
    target.set_property(&field, new, Protection::Writeable);
    0
}

pub(super) unsafe extern "C" fn host_length(c: *mut IonCall, object: *const IonValue, len: *mut usize) -> i32 {
    let c = unsafe { call(c) };
    let n = match c.object(unsafe { &*object }) {
        Ok(Value::Array(items)) => items.read().unwrap().len(),
        Ok(Value::IntArray(items)) => items.read().unwrap().len(),
        Ok(Value::FloatArray(items)) => items.read().unwrap().len(),
        Ok(other) => return refuse(c, format!("{} has no length", crate::bytecode::types::describe(other))),
        Err(message) => return refuse(c, message),
    };
    unsafe { *len = n };
    0
}

pub(super) unsafe extern "C" fn host_item(c: *mut IonCall, object: *const IonValue, index: usize, out: *mut IonValue) -> i32 {
    let c = unsafe { call(c) };
    let item = match c.object(unsafe { &*object }) {
        Ok(Value::Array(items)) => items.read().unwrap().get(index).cloned(),
        Ok(Value::IntArray(items)) => items.read().unwrap().get(index).copied().map(Value::Int),
        Ok(Value::FloatArray(items)) => items.read().unwrap().get(index).copied().map(Value::Float),
        Ok(other) => return refuse(c, format!("{} has no items", crate::bytecode::types::describe(other))),
        Err(message) => return refuse(c, message),
    };
    let Some(item) = item else { return refuse(c, format!("index {index} is out of range")) };
    match c.copy(&item, MAX_DEPTH) {
        Ok(value) => {
            unsafe { *out = value };
            0
        }
        Err(message) => refuse(c, message),
    }
}

pub(super) unsafe extern "C" fn host_set_item(c: *mut IonCall, object: *const IonValue, index: usize, value: *const IonValue) -> i32 {
    let c = unsafe { call(c) };
    let new = match c.value(unsafe { &*value }, MAX_DEPTH) {
        Ok(new) => new,
        Err(message) => return refuse(c, message),
    };
    let target = match c.object(unsafe { &*object }) {
        Ok(target) => target.clone(),
        Err(message) => return refuse(c, message),
    };
    let done = match (&target, &new) {
        (Value::Array(items), _) => items.write().unwrap().get_mut(index).map(|item| *item = new.clone()),
        (Value::IntArray(items), Value::Int(n)) => items.write().unwrap().get_mut(index).map(|item| *item = *n),
        (Value::FloatArray(items), Value::Float(n)) => items.write().unwrap().get_mut(index).map(|item| *item = *n),
        (Value::IntArray(_), _) => return refuse(c, format!("an [int] can't hold {}", crate::bytecode::types::describe(&new))),
        (Value::FloatArray(_), _) => {
            return refuse(c, format!("a [float] can't hold {}", crate::bytecode::types::describe(&new)));
        }
        (other, _) => return refuse(c, format!("{} has no items", crate::bytecode::types::describe(other))),
    };
    if done.is_none() { refuse(c, format!("index {index} is out of range")) } else { 0 }
}

pub(super) unsafe extern "C" fn host_fail(c: *mut IonCall, message: *const c_char) -> i32 {
    let c = unsafe { call(c) };
    let message = if message.is_null() {
        "the plugin failed".to_string()
    } else {
        unsafe { CStr::from_ptr(message) }.to_string_lossy().into_owned()
    };
    c.error = Some(message);
    0
}

fn give_back(c: &mut Call, result: Result<Value, String>, out: *mut IonValue) -> i32 {
    match result.and_then(|value| c.copy(&value, MAX_DEPTH)) {
        Ok(value) => {
            unsafe { *out = value };
            0
        }
        Err(message) => refuse(c, message),
    }
}

fn args_of(c: &Call, args: *const IonValue, argc: usize) -> Result<Vec<Value>, String> {
    unsafe { slice(args, argc) }.iter().map(|arg| c.value(arg, MAX_DEPTH)).collect()
}

pub(super) unsafe extern "C" fn host_call_function(
    c: *mut IonCall,
    function: *const c_char,
    args: *const IonValue,
    argc: usize,
    out: *mut IonValue,
) -> i32 {
    let c = unsafe { call(c) };
    let Some(function) = (unsafe { name(function) }) else { return refuse(c, "a function name that isn't UTF-8".to_string()) };
    let result = args_of(c, args, argc).and_then(|args| c.site.call_function(&function, args));
    give_back(c, result, out)
}

pub(super) unsafe extern "C" fn host_call_value(
    c: *mut IonCall,
    function: *const IonValue,
    args: *const IonValue,
    argc: usize,
    out: *mut IonValue,
) -> i32 {
    let c = unsafe { call(c) };
    let function = match c.object(unsafe { &*function }) {
        Ok(function @ Value::Function(_)) => function.clone(),
        Ok(other) => return refuse(c, format!("{} is not a function", crate::bytecode::types::describe(other))),
        Err(message) => return refuse(c, message),
    };
    let result = args_of(c, args, argc).and_then(|args| c.site.call_value(&function, args));
    give_back(c, result, out)
}
