//! Moving values into and out of a process's memory.
//!
//! The interpreter and the built-in functions use `Value`. Native code uses its own heap. A value
//! that crosses is always copied, so neither side ever holds an address of the other. Two references
//! to one array still lead to one array in the copy.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use super::heap::{Free, Heap, OutOfMemory, StackMaps, Stopped, broken};
use super::shape::*;
use super::{Context, Static};
use crate::builtin::properties::get_property;
use crate::bytecode::instruction::Bytecode;
use crate::bytecode::types::{FnTypes, LayoutKind, Ty};
use crate::lang::shared::Shared;
use crate::lang::types::{Function, FunctionType, Object, Protection, Value};

/// A value in native form: a tag, and the value's bits or the address of an object.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Any {
    pub tag: u64,
    pub payload: u64,
}

impl Any {
    pub const NIL: Any = Any { tag: NIL, payload: 0 };

    pub fn int(n: i64) -> Any {
        Any { tag: INT, payload: n as u64 }
    }

    pub fn bool(b: bool) -> Any {
        Any { tag: BOOL, payload: b as u64 }
    }

    pub fn object(address: *mut u64) -> Any {
        Any { tag: REF, payload: address as u64 }
    }

    /// The native form of a value that needs no memory.
    pub fn plain(value: &Value) -> Option<Any> {
        Some(match value {
            Value::Nil => Any::NIL,
            Value::Int(n) => Any::int(*n),
            Value::Float(n) => Any { tag: FLOAT, payload: n.to_bits() },
            Value::Bool(b) => Any::bool(*b),
            _ => return None,
        })
    }

    pub fn address(self) -> Option<*mut u64> {
        (self.tag == REF).then_some(self.payload as *mut u64)
    }

    /// The kind of the object, or 0 for a plain value.
    ///
    /// # Safety
    /// Like all functions here that follow an address: it must lead to an object in the heap of the
    /// process at hand, or to a constant.
    pub unsafe fn kind(self) -> u64 {
        self.address().map_or(0, |object| kind(unsafe { *object }))
    }
}

/// What the helpers and the collector need to know about a program.
#[derive(Default)]
pub(super) struct Runtime {
    pub shapes: Shapes,
    pub maps: StackMaps,
    /// Names of fields and built-in functions that native code refers to by number.
    pub names: Vec<String>,
    pub types: Vec<Ty>,
    /// Array literals.
    pub constants: Vec<Image>,
    pub functions: Vec<Option<Arc<FnTypes>>>,
    pub function_names: HashMap<String, usize>,
    /// Can this function be a value in native code?
    pub callable: Vec<bool>,
    /// An array without items, for a closure that captured nothing.
    pub empty: Static,
    /// The shape of each struct type that can be shared, by layout id.
    pub shared_shapes: Vec<Option<Arc<crate::lang::shared::SharedShape>>>,
}

/// Objects laid out as they will be in a heap, for an address that isn't known yet.
#[derive(Clone, Default)]
pub(super) struct Image {
    words: Vec<u64>,
    /// The words that hold an address, for now counted in words from the start.
    addresses: Vec<usize>,
    shared: Vec<(usize, Shared)>,
    /// Cells, signals, claims and guards, each held by the object at this place.
    syncs: Vec<(usize, Arc<crate::lang::sync::Sync>)>,
    root: Option<Any>,
}

struct Builder<'a> {
    runtime: &'a Runtime,
    image: Image,
    /// Where the copy of each container is.
    places: HashMap<usize, usize>,
    waiting: Vec<(Value, usize)>,
    /// Mutable copies of frozen arrays made on the way in; kept until the image is done so that
    /// no address in `places` is reused.
    keep: Vec<Value>,
}

impl Image {
    /// `None` if a part of the value has no native form.
    pub fn new(value: &Value, runtime: &Runtime) -> Option<Image> {
        if let Some(plain) = Any::plain(value) {
            return Some(Image { root: Some(plain), ..Image::default() });
        }
        let mut builder =
            Builder { runtime, image: Image::default(), places: HashMap::new(), waiting: Vec::new(), keep: Vec::new() };
        let place = builder.object(value)?;
        // The parts wait in a list, so a very deep value can't overflow the stack.
        while let Some((value, place)) = builder.waiting.pop() {
            builder.fill(&value, place)?;
        }
        builder.image.root = Some(Any { tag: REF, payload: place as u64 });
        Some(builder.image)
    }

    pub fn size(&self) -> usize {
        self.words.len() * 8
    }
}

impl Builder<'_> {
    /// Make room for the object of a value, once. Returns its place.
    fn object(&mut self, value: &Value) -> Option<usize> {
        // Native code has its own heap: a frozen array comes in as a copy that can change, as a
        // `static` did before (the frozen value itself is untouched).
        if let Value::Frozen(_) = value {
            let copy = crate::lang::frozen::thaw(value).ok()?;
            self.keep.push(copy.clone());
            return self.object(&copy);
        }
        let address = match value {
            Value::Array(items) => Arc::as_ptr(items) as usize,
            Value::IntArray(items) => Arc::as_ptr(items) as usize,
            Value::FloatArray(items) => Arc::as_ptr(items) as usize,
            Value::Object(object) => Arc::as_ptr(object) as usize,
            Value::Function(function) => Arc::as_ptr(function) as usize,
            Value::String(text) => return Some(self.text(text)),
            Value::Sync(sync) => {
                let place = self.room(header(SYNC, 0), SHARED_SIZE);
                self.image.syncs.push((place, sync.clone()));
                return Some(place);
            }
            Value::SharedInts(shared) => return Some(self.shared(header(SHARED_INTS, 0), shared)),
            Value::SharedFloats(shared) => return Some(self.shared(header(SHARED_FLOATS, 0), shared)),
            Value::SharedBools(shared) => return Some(self.shared(header(SHARED_BOOLS, 0), shared)),
            Value::SharedStruct(view) => {
                let place = self.room(header(SHARED_STRUCT, view.shape.layout.id), SHARED_STRUCT_SIZE);
                self.image.words[place + 3] = view.at as u64;
                self.image.shared.push((place, view.block.clone()));
                return Some(place);
            }
            _ => return None,
        };
        if let Some(place) = self.places.get(&address) {
            return Some(*place);
        }
        let (header, size) = match value {
            Value::Array(_) => (header(ARRAY, 0), ARRAY_SIZE),
            Value::IntArray(_) => (header(INT_ARRAY, 0), ARRAY_SIZE),
            Value::FloatArray(_) => (header(FLOAT_ARRAY, 0), ARRAY_SIZE),
            Value::Function(_) => (header(FUNCTION, 0), FUNCTION_SIZE),
            Value::Object(object) => {
                let object = object.read().unwrap();
                match &object.layout {
                    Some(layout) => {
                        let variant = match object.properties.get("@@").map(|p| &p.value) {
                            Some(Value::String(variant)) => Some(variant.as_str()),
                            _ => None,
                        };
                        let shape = match (&layout.kind, variant) {
                            (LayoutKind::Struct(_), _) => self.runtime.shapes.of_layout(layout.id).start,
                            (LayoutKind::Enum(_), Some(variant)) => {
                                self.runtime.shapes.of_variant(layout.id, variant)?
                            }
                            _ => return None,
                        };
                        (header(OBJECT, shape as u32), self.runtime.shapes.shapes[shape].size)
                    }
                    None if (object.locked && !object.frozen) || object.prototype.is_some() => return None,
                    None => (header(RECORD, 0), RECORD_SIZE),
                }
            }
            _ => return None,
        };
        let place = self.room(header, size);
        self.places.insert(address, place);
        self.waiting.push((value.clone(), place));
        Some(place)
    }

    fn room(&mut self, header: u64, size: usize) -> usize {
        let place = self.image.words.len();
        self.image.words.resize(place + size / 8, 0);
        self.image.words[place] = header;
        place
    }

    fn point(&mut self, at: usize, place: usize) {
        self.image.words[at] = place as u64;
        self.image.addresses.push(at);
    }

    fn text(&mut self, text: &str) -> usize {
        let place = self.room(header(TEXT, 0), START);
        self.image.words[place + 1] = text.len() as u64;
        self.image.words.extend(text.as_bytes().chunks(8).map(|bytes| {
            let mut word = [0; 8];
            word[..bytes.len()].copy_from_slice(bytes);
            u64::from_le_bytes(word)
        }));
        place
    }

    fn shared(&mut self, header: u64, shared: &Shared) -> usize {
        let place = self.room(header, SHARED_SIZE);
        self.image.shared.push((place, shared.clone()));
        place
    }

    /// Write a value into an `any` slot.
    fn any(&mut self, value: &Value, at: usize) -> Option<()> {
        match Any::plain(value) {
            Some(plain) => {
                self.image.words[at] = plain.tag;
                self.image.words[at + 1] = plain.payload;
            }
            None => {
                let place = self.object(value)?;
                self.image.words[at] = REF;
                self.point(at + 1, place);
            }
        }
        Some(())
    }

    fn slot(&mut self, value: &Value, ty: &Ty, at: usize) -> Option<()> {
        match slot_kind(ty) {
            SlotKind::Any => self.any(value, at)?,
            SlotKind::Word => self.image.words[at] = Any::plain(value)?.payload,
            SlotKind::Ref => {
                let place = self.object(value)?;
                self.point(at, place);
            }
        }
        Some(())
    }

    fn fill(&mut self, value: &Value, place: usize) -> Option<()> {
        match value {
            Value::Array(items) => {
                let items = items.read().unwrap();
                let slots = self.room(header(ITEMS, 0), START + 16 * items.len());
                self.image.words[slots + 1] = items.len() as u64;
                self.image.words[place + 1] = items.len() as u64;
                self.point(place + 2, slots);
                for (i, item) in items.iter().enumerate() {
                    self.any(item, slots + 2 + 2 * i)?;
                }
            }
            Value::IntArray(items) => {
                let items = items.read().unwrap();
                self.words(place, items.iter().map(|item| *item as u64), items.len());
            }
            Value::FloatArray(items) => {
                let items = items.read().unwrap();
                self.words(place, items.iter().map(|item| item.to_bits()), items.len());
            }
            Value::Function(function) => {
                let function = function.read().unwrap();
                let index = *self.runtime.function_names.get(&function.name)?;
                if !self.runtime.callable[index] {
                    return None;
                }
                self.image.words[place + 1] = index as u64;
                self.any(function.bound_this.as_ref().unwrap_or(&Value::Nil), place + 2)?;
                match &function.closure_env {
                    Some(captured) => {
                        let captured = self.object(&Value::Array(Arc::clone(captured)))?;
                        self.point(place + 4, captured);
                    }
                    None => self.image.words[place + 4] = self.runtime.empty.address(),
                }
            }
            Value::Object(object) => {
                let object = object.read().unwrap();
                match &object.layout {
                    Some(layout) => {
                        let runtime = self.runtime;
                        let shape = &runtime.shapes.shapes[id(self.image.words[place]) as usize];
                        // An enum also has its payload under '0', '1' and so on.
                        let is_other = |name: &String| {
                            !name.starts_with('@') && name.parse::<usize>().is_err() && layout.field(name).is_none()
                        };
                        if object.properties.keys().any(is_other) {
                            // It has its own version of a method.
                            return None;
                        }
                        for (i, slot) in shape.slots.iter().enumerate() {
                            let value = match &layout.kind {
                                LayoutKind::Struct(fields) => object.properties.get(&fields[i].0)?,
                                LayoutKind::Enum(_) => object.properties.get(&format!("@payload_{}", i))?,
                            };
                            self.slot(&value.value, &slot.ty, place + slot.offset / 8)?;
                        }
                    }
                    None => {
                        let fields: Vec<(String, Value)> = object
                            .properties
                            .iter()
                            .map(|(name, property)| (name.clone(), property.value.clone()))
                            .chain(object.indexed.iter().enumerate().filter_map(|(i, property)| {
                                Some((i.to_string(), property.as_ref()?.value.clone()))
                            }))
                            .collect();
                        let slots = self.room(header(ITEMS, 0), START + 32 * fields.len());
                        self.image.words[slots + 1] = 2 * fields.len() as u64;
                        self.image.words[place + 1] = fields.len() as u64;
                        self.point(place + 2, slots);
                        for (i, (name, value)) in fields.into_iter().enumerate() {
                            self.any(&Value::String(name), slots + 2 + 4 * i)?;
                            self.any(&value, slots + 4 + 4 * i)?;
                        }
                    }
                }
            }
            _ => return None,
        }
        Some(())
    }

    fn words(&mut self, place: usize, items: impl Iterator<Item = u64>, length: usize) {
        let words = self.room(header(WORDS, 0), START);
        self.image.words[words + 1] = length as u64;
        self.image.words.extend(items);
        self.image.words[place + 1] = length as u64;
        self.point(place + 2, words);
    }
}

/// A process's memory while its native code stands still.
pub(super) struct Machine<'a> {
    pub context: *mut Context,
    pub heap: &'a mut Heap,
    pub runtime: &'a Runtime,
    pub bytecode: &'a Bytecode,
    /// Bytes that the collector copied.
    pub copied: usize,
}

impl Machine<'_> {
    fn context(&mut self) -> &mut Context {
        // SAFETY: the `Activation` owns it, and native code isn't running.
        unsafe { &mut *self.context }
    }

    /// A value that native code passed. A collection can move it, so read it again after `reserve`.
    pub fn arg(&mut self, i: usize) -> Any {
        let context = self.context();
        Any { tag: context.tags[i], payload: context.bits[i] | context.refs[i] }
    }

    /// Say how many places hold values that the collector must keep.
    pub fn set_count(&mut self, count: usize) {
        self.context().count = count as u32;
    }

    pub fn set(&mut self, i: usize, value: Any) {
        let context = self.context();
        let is_ref = value.tag == REF;
        context.tags[i] = value.tag;
        context.bits[i] = if is_ref { 0 } else { value.payload };
        context.refs[i] = if is_ref { value.payload } else { 0 };
    }

    /// Make room for `size` bytes.
    pub fn reserve(&mut self, size: usize) -> Result<(), String> {
        let context = self.context;
        // SAFETY: the arguments and the stopped stack hold every address the process still uses.
        let copied = unsafe {
            let count = (*context).count as usize;
            let mut roots: Vec<&mut u64> = (&mut (*context).refs)[..count].iter_mut().collect();
            let stack = Stopped { sp: (*context).native_sp };
            let free: &mut Free = &mut (*context).free;
            self.heap.reserve(free, size, &mut roots, stack, &self.runtime.maps, &self.runtime.shapes)
        };
        self.copied += copied.map_err(|OutOfMemory| "out of memory".to_string())?;
        Ok(())
    }

    /// Take `size` bytes that `reserve` made room for. The caller fills them before the next
    /// `reserve`.
    pub fn alloc(&mut self, header: u64, size: usize) -> *mut u64 {
        let free = &mut self.context().free;
        assert!(free.end - free.next >= size, "native code: memory wasn't reserved");
        let object = free.next as *mut u64;
        free.next += size;
        // SAFETY: the space is free and big enough.
        unsafe { *object = header };
        object
    }

    pub fn text(&mut self, text: &str) -> Result<Any, String> {
        self.reserve(text_size(text.len()))?;
        Ok(self.write_text(&[text], text.len()))
    }

    /// Needs `text_size(length)` reserved bytes.
    pub fn write_text(&mut self, parts: &[&str], length: usize) -> Any {
        let object = self.alloc(header(TEXT, 0), text_size(length));
        // SAFETY: the object has room for all the bytes.
        unsafe {
            *object.add(1) = length as u64;
            let mut to = object.add(2).cast::<u8>();
            for part in parts {
                std::ptr::copy_nonoverlapping(part.as_ptr(), to, part.len());
                to = to.add(part.len());
            }
        }
        Any::object(object)
    }

    pub fn put(&mut self, image: &Image) -> Result<Any, String> {
        let Some(root) = image.root else { return Ok(Any::NIL) };
        if root.tag != REF {
            return Ok(root);
        }
        self.reserve(image.size())?;
        let start = self.alloc(0, image.size());
        // SAFETY: the image is exactly as big as the reserved memory, and its addresses lead into it.
        unsafe {
            std::ptr::copy_nonoverlapping(image.words.as_ptr(), start, image.words.len());
            for at in &image.addresses {
                *start.add(*at) = start.add(*start.add(*at) as usize) as u64;
            }
            for (at, shared) in &image.shared {
                let (items, length) = shared.clone().into_raw();
                *start.add(at + 1) = items as u64;
                *start.add(at + 2) = length as u64;
                self.heap.add_shared(start.add(*at) as usize);
            }
            for (at, sync) in &image.syncs {
                *start.add(at + 1) = Arc::into_raw(sync.clone()) as u64;
                self.heap.add_shared(start.add(*at) as usize);
            }
            Ok(Any::object(start.add(root.payload as usize)))
        }
    }

    /// Copy a value in. `None` if it has no native form.
    pub fn import(&mut self, value: &Value) -> Option<Result<Any, String>> {
        if let Value::String(text) = value {
            return Some(self.text(text));
        }
        let image = Image::new(value, self.runtime)?;
        Some(self.put(&image))
    }

    /// Copy values out together, so that what they share stays shared.
    pub fn export_all(&self, values: &[Any]) -> Vec<Value> {
        let mut exporter = Exporter {
            runtime: self.runtime,
            bytecode: self.bytecode,
            values: HashMap::new(),
            waiting: Vec::new(),
        };
        // SAFETY: the values come from this process.
        unsafe {
            let copies = values.iter().map(|value| exporter.value(*value)).collect();
            while let Some((object, value)) = exporter.waiting.pop() {
                exporter.fill(object, &value);
            }
            copies
        }
    }

    /// Copy a value out.
    pub fn export(&self, value: Any) -> Value {
        let mut exporter = Exporter {
            runtime: self.runtime,
            bytecode: self.bytecode,
            values: HashMap::new(),
            waiting: Vec::new(),
        };
        // SAFETY: `value` comes from this process.
        unsafe {
            let copy = exporter.value(value);
            while let Some((object, value)) = exporter.waiting.pop() {
                exporter.fill(object, &value);
            }
            copy
        }
    }

    /// Does a value have this type?
    pub fn admits(&self, value: Any, ty: &Ty) -> bool {
        match ty {
            Ty::Any => true,
            Ty::Fn(sig) => unsafe {
                value.kind() == FUNCTION
                    && self.runtime.functions[*value.address().unwrap().add(1) as usize].as_ref().is_some_and(
                        |types| types.this == Ty::Any && types.params == sig.params && types.ret == sig.ret,
                    )
            },
            _ if slot_kind(ty) == SlotKind::Word => value.tag == tag_of(ty),
            _ => value.address().is_some_and(|object| {
                header_fits(&self.runtime.shapes, unsafe { *object }, ty)
            }),
        }
    }

    /// What `bytecode::types::describe` says about a value.
    pub fn describe(&self, value: Any) -> String {
        let shapes = &self.runtime.shapes.shapes;
        let name = match value.tag {
            NIL => "nil",
            INT => "int",
            FLOAT => "float",
            BOOL => "bool",
            // SAFETY: `value` comes from this process.
            _ => match unsafe { value.kind() } {
                TEXT => "text",
                ARRAY => "[any]",
                INT_ARRAY => "[int]",
                FLOAT_ARRAY => "[float]",
                SHARED_INTS => "shared [int]",
                SHARED_FLOATS => "shared [float]",
                SHARED_BOOLS => "shared [bool]",
                SHARED_STRUCT => {
                    let layout = id(unsafe { *value.address().unwrap() });
                    return format!("shared {}", self.runtime.shapes.layout(layout).name);
                }
                FUNCTION => "function",
                SYNC => "shared cell or signal",
                RECORD => "record",
                _ => &shapes[id(unsafe { *value.address().unwrap() }) as usize].layout.name,
            },
        };
        name.to_string()
    }
}

pub(super) const fn text_size(length: usize) -> usize {
    START + length.next_multiple_of(8)
}

/// The text in a text object.
///
/// # Safety
/// There must be a text object at this address, and nothing may move it while the result is used.
pub(super) unsafe fn text_at<'a>(object: *const u64) -> &'a str {
    unsafe {
        let bytes = std::slice::from_raw_parts(object.add(2).cast::<u8>(), *object.add(1) as usize);
        // Texts are only made from whole Rust strings.
        std::str::from_utf8_unchecked(bytes)
    }
}

/// The items of an array object, as pairs of words for a general array.
///
/// # Safety
/// As for `text_at`, with an array object.
pub(super) unsafe fn items_at(object: *const u64) -> *mut u64 {
    unsafe { (*object.add(2) as *mut u64).add(2) }
}

/// # Safety
/// `slot` must be an `any` slot.
pub(super) unsafe fn any_at(slot: *const u64) -> Any {
    unsafe { Any { tag: *slot, payload: *slot.add(1) } }
}

/// # Safety
/// `object` must have the shape that `slot` belongs to.
pub(super) unsafe fn slot_at(object: *const u64, slot: &Slot) -> Any {
    unsafe {
        let at = object.add(slot.offset / 8);
        match slot_kind(&slot.ty) {
            SlotKind::Any => any_at(at),
            _ => Any { tag: tag_of(&slot.ty), payload: *at },
        }
    }
}

struct Exporter<'a> {
    runtime: &'a Runtime,
    bytecode: &'a Bytecode,
    values: HashMap<u64, Value>,
    waiting: Vec<(*const u64, Value)>,
}

impl Exporter<'_> {
    /// The copy of a value. A container starts empty and waits to be filled.
    unsafe fn value(&mut self, value: Any) -> Value {
        match value.tag {
            NIL => return Value::Nil,
            INT => return Value::Int(value.payload as i64),
            FLOAT => return Value::Float(f64::from_bits(value.payload)),
            BOOL => return Value::Bool(value.payload != 0),
            _ => {}
        }
        if let Some(copy) = self.values.get(&value.payload) {
            return copy.clone();
        }
        let object = value.payload as *const u64;
        unsafe {
            let length = || *object.add(1) as usize;
            let copy = match kind(*object) {
                TEXT => return Value::String(text_at(object).to_string()),
                INT_ARRAY => {
                    let items = std::slice::from_raw_parts(items_at(object).cast::<i64>(), length());
                    Value::IntArray(Arc::new(RwLock::new(items.to_vec())))
                }
                FLOAT_ARRAY => {
                    let items = std::slice::from_raw_parts(items_at(object).cast::<f64>(), length());
                    Value::FloatArray(Arc::new(RwLock::new(items.to_vec())))
                }
                SYNC => {
                    let mine = Arc::from_raw(*object.add(1) as *const crate::lang::sync::Sync);
                    let copy = mine.clone();
                    // The object in the heap keeps its hold.
                    std::mem::forget(mine);
                    return Value::Sync(copy);
                }
                kind if is_shared(kind) => {
                    let mine = Shared::from_raw(length() as *const _, *object.add(2) as usize);
                    let shared = mine.clone();
                    // The object in the heap keeps its hold.
                    let _ = mine.into_raw();
                    return match kind {
                        SHARED_INTS => Value::SharedInts(shared),
                        SHARED_FLOATS => Value::SharedFloats(shared),
                        SHARED_BOOLS => Value::SharedBools(shared),
                        _ => match self.runtime.shared_shapes.get(id(*object) as usize) {
                            Some(Some(shape)) => Value::SharedStruct(crate::lang::shared::SharedView {
                                block: shared,
                                at: *object.add(3) as usize,
                                shape: shape.clone(),
                            }),
                            _ => broken(*object),
                        },
                    };
                }
                ARRAY => Value::Array(Arc::new(RwLock::new(Vec::with_capacity(length())))),
                RECORD | OBJECT => Value::Object(Arc::new(RwLock::new(Object::new(None)))),
                FUNCTION => {
                    let function = self.bytecode.functions[length()].clone();
                    Value::Function(Arc::new(RwLock::new(function)))
                }
                _ => broken(*object),
            };
            if !matches!(copy, Value::IntArray(_) | Value::FloatArray(_)) {
                self.waiting.push((object, copy.clone()));
            }
            self.values.insert(value.payload, copy.clone());
            copy
        }
    }

    unsafe fn fill(&mut self, object: *const u64, copy: &Value) {
        unsafe {
            match copy {
                Value::Array(items) => {
                    let mut items = items.write().unwrap();
                    for i in 0..*object.add(1) as usize {
                        items.push(self.value(any_at(items_at(object).add(2 * i))));
                    }
                }
                Value::Function(function) => {
                    let this = self.value(any_at(object.add(2)));
                    let captured = *object.add(4);
                    let captured = (captured != self.runtime.empty.address())
                        .then(|| self.value(Any { tag: REF, payload: captured }));
                    let mut function: std::sync::RwLockWriteGuard<'_, Function> = function.write().unwrap();
                    function.bound_this = (this != Value::Nil).then_some(this);
                    if let Some(Value::Array(captured)) = captured {
                        function.fn_type = FunctionType::Closure;
                        function.closure_env = Some(captured);
                    }
                }
                Value::Object(copy) if kind(*object) == RECORD => {
                    let mut copy = copy.write().unwrap();
                    for i in 0..*object.add(1) as usize {
                        let field = items_at(object).add(4 * i);
                        let name = text_at(*field.add(1) as *const u64);
                        let value = self.value(any_at(field.add(2)));
                        copy.set_property(name, value, Protection::Writeable);
                    }
                }
                Value::Object(copy) => {
                    let shape = &self.runtime.shapes.shapes[id(*object) as usize];
                    let layout = &shape.layout;
                    let mut copy = copy.write().unwrap();
                    copy.prototype = self.bytecode.object_inits.iter().find(|(name, _)| *name == layout.name)
                        .map(|(_, prototype)| Arc::clone(prototype));
                    copy.layout = Some(Arc::clone(layout));
                    if let Some(variant) = shape.variant_name() {
                        copy.set_property("@", Value::String(layout.name.clone()), Protection::Readonly);
                        copy.set_property("@@", Value::String(variant.to_string()), Protection::Readonly);
                    }
                    for (i, slot) in shape.slots.iter().enumerate() {
                        let value = self.value(slot_at(object, slot));
                        match &layout.kind {
                            LayoutKind::Struct(fields) => {
                                copy.set_property(&fields[i].0, value, Protection::Writeable);
                            }
                            LayoutKind::Enum(_) => {
                                let name = format!("@payload_{}", i);
                                copy.set_property(&name, value.clone(), Protection::Writeable);
                                copy.set_property(&i.to_string(), value, Protection::Writeable);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

/// Is this the name of a method of a built-in type? Then a value of unknown type can have it.
pub(super) fn is_builtin_method(name: &str) -> bool {
    let shared = Shared::from_ints(&[]);
    [
        Value::Int(0),
        Value::Float(0.0),
        Value::Bool(false),
        Value::String(String::new()),
        Value::Array(Arc::default()),
        Value::IntArray(Arc::default()),
        Value::FloatArray(Arc::default()),
        Value::SharedInts(shared),
    ]
    .iter()
    .any(|value| matches!(get_property(value, name, false), Some(Value::Function(_))))
}
