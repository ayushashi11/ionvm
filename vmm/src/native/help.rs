//! What native code asks the VM to do.
//!
//! Native code puts its arguments in the `Context`, says what it needs and switches to the worker's
//! stack. The VM does it here, puts the answer in place of the first argument and switches back. An
//! error ends the process.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

use super::shape::*;
use super::values::{Any, Machine, any_at, items_at, slot_at, text_at, text_size};
use crate::builtin::arrays::{outside, wrong_index, wrong_item};
use crate::builtin::{arithmetic, call_native_with_bytecode};
use crate::bytecode::types::Ty;
use crate::bytecode::opcode::Opcode::{self, *};
use crate::lang::format::format_value_with_spec;
use crate::lang::types::Value;

/// What native code can ask for. The arguments are in the `Context`.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Help {
    /// `size`: make room.
    Collect,
    /// `length`: an array of zeros. `extra` is the kind.
    NewArray,
    /// A copy of the array literal `extra`.
    Constant,
    /// `left, right`: the instruction `extra`, as the interpreter does it.
    Binary,
    /// `value`: `not`.
    Not,
    /// `left, right`: are they equal?
    Equal,
    /// The arguments as one text.
    Text,
    /// `value, spec`
    Format,
    /// Call the built-in function named `extra`.
    Builtin,
    /// `array, item`
    Push,
    /// `array`: an option. `extra` is the id of the shape of `none`, and 65536 times that of `some`.
    Pop,
    /// `array, index`: a result, or nil if the index isn't an int. `extra` is the id of the shape of
    /// `err`, and 65536 times that of `ok`.
    Get,
    /// `array, index`: `array[index]`.
    Index,
    /// `array, index, item`: `array[index] = item`.
    SetIndex,
    /// `array`: its length, or 0 if it has none.
    Length,
    /// `object`: the property named `extra`, or nil.
    Field,
    /// `object`: the property named `extra`, or the tag `MISSING`.
    Find,
    /// `object, value`: store under the name `extra`.
    SetField,
    NewRecord,
    /// `array`: a shared copy.
    Share,
    /// `array, index, n`
    SharedAdd,
    /// `array, index, expected, new`
    SwapIf,
    /// `value`: does it have the type `extra`?
    Admits,
    /// `value`: it was called, with `extra` arguments, but that can't be.
    BadCall,
    /// Call the function `extra`, which the interpreter runs. `Activation::resume` hands it to the VM.
    Call,
    /// `pid, message`: send a copy. Handed to the VM like `Call`.
    Send,
    /// `args`: start a process with the function `extra`, or with the function value in place 0 if
    /// `extra` is `u32::MAX`. Handed to the VM like `Call`.
    Spawn,
    /// Take the next message, and wait for one if there is none. Handed to the VM like `Call`.
    Receive,
    /// A step of a selective receive: `extra` is a `MailboxOp`. Handed to the VM like `Call`.
    Mailbox,
    /// A shared-memory built-in (`lang::sync`) named `extra`, which may have to wait. Handed to the
    /// VM like `Call`.
    Sync,
}

/// The steps of a selective receive, as `Help::Mailbox` names them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum MailboxOp {
    Start,
    Has,
    Peek,
    Next,
    Take,
    /// `after`
    Wait,
}

impl MailboxOp {
    pub(crate) const ALL: [MailboxOp; 6] =
        [MailboxOp::Start, MailboxOp::Has, MailboxOp::Peek, MailboxOp::Next, MailboxOp::Take, MailboxOp::Wait];
}

/// The instructions of `Help::Binary`.
pub(super) const BINARY: [Opcode; 11] = [Add, Sub, Mul, Div, Rem, Lt, Le, Gt, Ge, And, Or];

/// The answer of `Find` when there is no such property.
pub(super) const MISSING: u64 = 5;

impl Help {
    const ALL: [Help; 30] = {
        use Help::*;
        [
            Collect, NewArray, Constant, Binary, Not, Equal, Text, Format, Builtin, Push, Pop, Get, Index,
            SetIndex, Length, Field, Find, SetField, NewRecord, Share, SharedAdd, SwapIf, Admits, BadCall,
            Call, Send, Spawn, Receive, Mailbox, Sync,
        ]
    };
}

impl Machine<'_> {
    /// Do what native code asked for.
    pub fn help(&mut self, help: u32, extra: u32, function: u32) -> Result<(), String> {
        let help = Help::ALL[help as usize];
        // SAFETY: every address here comes from the process's own memory, whose objects the compiler
        // and this module only make whole. None is used after a `reserve`, which can move it.
        match unsafe { self.answer(help, extra) } {
            Ok(answer) => {
                self.set(0, answer);
                Ok(())
            }
            Err(message) if matches!(help, Help::SetField | Help::BadCall | Help::Collect) => Err(message),
            Err(message) => {
                let name = &self.bytecode.functions[function as usize].name;
                Err(format!("in '{}': {}", name, message))
            }
        }
    }

    /// `static_get(name)`: this run's own instance of the static. The first read copies the frozen
    /// template into this heap; the heap keeps it, so changes last as long as the run does.
    fn static_get(&mut self, args: &[Value]) -> Result<Any, String> {
        let [Value::String(name)] = args else { return Ok(Any::NIL) };
        if let Some((_, address)) = self.heap.statics.iter().find(|(kept, _)| kept == name) {
            return Ok(Any { tag: REF, payload: *address });
        }
        let Some(copy) = crate::lang::statics::get(crate::builtin::program_key(Some(self.bytecode)), name) else {
            return Ok(Any::NIL);
        };
        let value = self.import(&copy).unwrap_or_else(|| Err("a static that native code can't hold".to_string()))?;
        if value.tag == REF {
            self.heap.statics.push((name.clone(), value.payload));
        }
        Ok(value)
    }

    unsafe fn answer(&mut self, help: Help, extra: u32) -> Result<Any, String> {
        unsafe {
            let first = self.arg(0);
            Ok(match help {
                Help::Collect => {
                    self.reserve(first.payload as usize)?;
                    Any::NIL
                }
                Help::NewArray => {
                    let length = (first.payload as i64).max(0) as usize;
                    let size = length.checked_mul(8).ok_or("out of memory")?;
                    self.reserve(ARRAY_SIZE + START + size)?;
                    let words = self.alloc(header(WORDS, 0), START + size);
                    *words.add(1) = length as u64;
                    std::ptr::write_bytes(words.add(2), 0, length);
                    self.array(extra as u64, length, words)
                }
                Help::Constant => {
                    let runtime = self.runtime;
                    self.put(&runtime.constants[extra as usize])?
                }
                Help::Binary => {
                    let (left, right) = (self.light(first), self.light(self.arg_at(1)));
                    match arithmetic::general(BINARY[extra as usize], &left, &right) {
                        Ok(Value::String(text)) => self.text(&text)?,
                        Ok(value) => self.import(&value).unwrap_or(Ok(Any::NIL))?,
                        Err(message) => return Err(message),
                    }
                }
                Help::Not => match first.tag {
                    BOOL => Any::bool(first.payload == 0),
                    INT => Any::int(!(first.payload as i64)),
                    _ => Any::NIL,
                },
                Help::Equal => Any::bool(self.equal(first, self.arg_at(1))),
                Help::Text => self.join()?,
                Help::Format => {
                    let spec = if self.count() > 1 { self.to_text(self.arg_at(1)) } else { String::new() };
                    let text = format_value_with_spec(&self.export(first), &spec);
                    self.text(&text)?
                }
                Help::Builtin => {
                    let runtime = self.runtime;
                    let name = &runtime.names[extra as usize];
                    let args: Vec<Value> = (0..self.count()).map(|i| self.export(self.arg_at(i))).collect();
                    if name == "__fail" {
                        return Err(crate::builtin::fail_message(&args));
                    }
                    if name == "static_get" {
                        return self.static_get(&args);
                    }
                    let result = call_native_with_bytecode(name, &args, Some(self.bytecode));
                    drop(args);
                    self.import(&result.unwrap_or(Value::Nil))
                        .unwrap_or_else(|| Err(format!("'{}' gave a value that native code can't hold", name)))?
                }
                Help::Push => {
                    self.push()?;
                    Any::NIL
                }
                Help::Pop => {
                    if !matches!(first.kind(), ARRAY | INT_ARRAY | FLOAT_ARRAY) {
                        return Ok(Any::NIL);
                    }
                    self.reserve(OPTION_ROOM)?;
                    let array = self.arg(0).address().unwrap();
                    let length = *array.add(1) as usize;
                    let item = length.checked_sub(1).map(|last| {
                        let item = item_at(array, last);
                        *array.add(1) = last as u64;
                        // The collector goes through all the room, so nothing may stay behind.
                        if kind(*array) == ARRAY {
                            items_at(array).add(2 * last).write_bytes(0, 2);
                        }
                        item
                    });
                    self.option(extra, item)
                }
                Help::Get => {
                    let index = self.arg(1);
                    if index.tag != INT {
                        return Ok(Any::NIL);
                    }
                    let at = index.payload as i64;
                    let length = length_of(self.arg(0));
                    let message = match length {
                        Some(length) if usize::try_from(at).is_ok_and(|at| at < length) => None,
                        Some(length) => Some(outside(at, length)),
                        None => Some("not an array".to_string()),
                    };
                    match message {
                        None => {
                            self.reserve(OPTION_ROOM)?;
                            let array = self.arg(0);
                            let item = item_at(array.address().unwrap(), at as usize);
                            self.result(extra, Ok(item))
                        }
                        Some(message) => {
                            self.reserve(OPTION_ROOM + text_size(message.len()))?;
                            let text = self.write_text(&[&message], message.len());
                            self.result(extra, Err(text))
                        }
                    }
                }
                Help::Index => self.index(first, self.arg_at(1))?,
                Help::SetIndex => {
                    let (index, item) = (self.arg(1), self.arg(2));
                    let Some(length) = length_of(first) else {
                        return Err(format!("can't store an item in {}", self.describe(first)));
                    };
                    let place = self.place(index, length)?;
                    let array = first.address().unwrap();
                    self.item_fits(array, item)?;
                    match kind(*array) {
                        ARRAY => items_at(array).add(2 * place).cast::<Any>().write(item),
                        INT_ARRAY | FLOAT_ARRAY => *items_at(array).add(place) = item.payload,
                        _ => shared_item(array, place).store(item.payload, SeqCst),
                    }
                    Any::NIL
                }
                Help::Length => Any::int(match first.kind() {
                    TEXT => *first.address().unwrap().add(1) as i64,
                    _ => length_of(first).unwrap_or(0) as i64,
                }),
                Help::Field | Help::Find => {
                    let runtime = self.runtime;
                    match self.property(first, &runtime.names[extra as usize])? {
                        Some(value) => value,
                        None if help == Help::Find => Any { tag: MISSING, payload: 0 },
                        None => Any::NIL,
                    }
                }
                Help::SetField => {
                    let runtime = self.runtime;
                    self.set_property(&runtime.names[extra as usize])?;
                    Any::NIL
                }
                Help::NewRecord => {
                    self.reserve(RECORD_SIZE + START)?;
                    let items = self.alloc(header(ITEMS, 0), START);
                    *items.add(1) = 0;
                    let record = self.alloc(header(RECORD, 0), RECORD_SIZE);
                    *record.add(1) = 0;
                    *record.add(2) = items as u64;
                    Any::object(record)
                }
                Help::Share => {
                    let value = self.export(first);
                    let shared = match (extra, &value) {
                        (0, _) => crate::builtin::arrays::share(&value, &Ty::Int)?,
                        (1, _) => crate::builtin::arrays::share(&value, &Ty::Float)?,
                        (2, _) => crate::builtin::arrays::share(&value, &Ty::Bool)?,
                        (_, Value::Object(_)) => {
                            let layouts = self.bytecode.layouts.as_deref().unwrap_or_default();
                            crate::builtin::arrays::share_struct(&value, layouts)?
                        }
                        _ => return Err(format!("{} can't be shared", self.describe(first))),
                    };
                    self.import(&shared).unwrap_or(Err(String::new()))?
                }
                // A field of a shared struct is found by its name, which the VM's own form does.
                Help::SharedAdd | Help::SwapIf if first.kind() == SHARED_STRUCT => {
                    let name = if help == Help::SharedAdd { "shared_add" } else { "shared_swap_if" };
                    let args: Vec<Value> = (0..self.count()).map(|i| self.export(self.arg_at(i))).collect();
                    let result = crate::builtin::arrays::method(name, &args).unwrap_or(Ok(Value::Nil))?;
                    drop(args);
                    self.import(&result).unwrap_or_else(|| Err(format!("'{}' gave a value that native code can't hold", name)))?
                }
                Help::SharedAdd if first.kind() == SHARED_BOOLS => return Err("bools can't be added to".to_string()),
                Help::SharedAdd => {
                    let (index, n) = (self.arg(1), self.arg(2));
                    let place = self.place(index, length_of(first).unwrap_or(0))?;
                    let array = first.address().unwrap();
                    self.item_fits(array, n)?;
                    let item = shared_item(array, place);
                    if kind(*array) == SHARED_INTS {
                        Any { tag: INT, payload: item.fetch_add(n.payload, SeqCst) }
                    } else {
                        let add = |bits| Some((f64::from_bits(bits) + f64::from_bits(n.payload)).to_bits());
                        let old = item.try_update(SeqCst, SeqCst, add).unwrap_or_default();
                        Any { tag: FLOAT, payload: old }
                    }
                }
                Help::SwapIf => {
                    let (index, expected, new) = (self.arg(1), self.arg(2), self.arg(3));
                    let place = self.place(index, length_of(first).unwrap_or(0))?;
                    let array = first.address().unwrap();
                    self.item_fits(array, expected)?;
                    self.item_fits(array, new)?;
                    let item = shared_item(array, place);
                    Any::bool(item.compare_exchange(expected.payload, new.payload, SeqCst, SeqCst).is_ok())
                }
                Help::Admits => {
                    let runtime = self.runtime;
                    Any::bool(self.admits(first, &runtime.types[extra as usize]))
                }
                Help::Call | Help::Send | Help::Spawn | Help::Receive | Help::Mailbox | Help::Sync => return Err("IonVM bug: a request for the VM wasn't handed over".to_string()),
                Help::BadCall => {
                    if first.kind() != FUNCTION {
                        return Err("callee not callable".to_string());
                    }
                    let index = *first.address().unwrap().add(1) as usize;
                    return Err(format!(
                        "'{}' takes {} argument(s), got {}",
                        self.bytecode.functions[index].name,
                        self.bytecode.functions[index].argument_count,
                        extra
                    ));
                }
            })
        }
    }

    pub(super) fn count(&self) -> usize {
        // SAFETY: as in `arg`.
        unsafe { (*self.context).count as usize }
    }

    /// Like `arg`, for use inside other calls.
    fn arg_at(&self, i: usize) -> Any {
        // SAFETY: as in `arg`.
        unsafe {
            let context = &*self.context;
            Any { tag: context.tags[i], payload: context.bits[i] | context.refs[i] }
        }
    }

    /// Needs `ARRAY_SIZE` reserved bytes.
    unsafe fn array(&mut self, kind: u64, length: usize, items: *mut u64) -> Any {
        let array = self.alloc(header(kind, 0), ARRAY_SIZE);
        unsafe {
            *array.add(1) = length as u64;
            *array.add(2) = items as u64;
        }
        Any::object(array)
    }

    /// Plain values, texts and arrays of numbers as they are. Operators treat everything else alike.
    unsafe fn light(&self, value: Any) -> Value {
        if value.tag != REF {
            return self.export(value);
        }
        match unsafe { value.kind() } {
            TEXT | INT_ARRAY | FLOAT_ARRAY => self.export(value),
            _ => Value::Array(Default::default()),
        }
    }

    /// What `Value::to_str` gives.
    unsafe fn to_text(&self, value: Any) -> String {
        unsafe {
            let length = || *value.address().unwrap().add(1);
            match value.kind() {
                0 | TEXT => self.export(value).to_str(),
                ARRAY => format!("[Array len={}]", length()),
                INT_ARRAY => format!("[IntArray len={}]", length()),
                FLOAT_ARRAY => format!("[FloatArray len={}]", length()),
                SHARED_INTS | SHARED_FLOATS | SHARED_BOOLS => format!("[Shared len={}]", length_of(value).unwrap_or(0)),
                SHARED_STRUCT => self.export(value).to_str(),
                FUNCTION => format!("[Function {}]", self.bytecode.functions[length() as usize].name),
                SYNC => "[Shared cell or signal]".to_string(),
                _ => "[Object]".to_string(),
            }
        }
    }

    unsafe fn join(&mut self) -> Result<Any, String> {
        unsafe {
            // The text of each argument that isn't a text already.
            let made: Vec<Option<String>> = (0..self.count())
                .map(|i| self.arg_at(i))
                .map(|value| (value.kind() != TEXT).then(|| self.to_text(value)))
                .collect();
            let length = made.iter().enumerate().map(|(i, made)| match made {
                Some(text) => text.len(),
                None => *self.arg_at(i).address().unwrap().add(1) as usize,
            });
            let length = length.sum();
            self.reserve(text_size(length))?;
            let parts: Vec<&str> = made
                .iter()
                .enumerate()
                .map(|(i, made)| match made {
                    Some(text) => text.as_str(),
                    None => text_at(self.arg_at(i).address().unwrap()),
                })
                .collect();
            Ok(self.write_text(&parts, length))
        }
    }

    fn place(&self, index: Any, length: usize) -> Result<usize, String> {
        if index.tag != INT {
            return Err(wrong_index(&self.describe(index)));
        }
        let index = index.payload as i64;
        usize::try_from(index).ok().filter(|place| *place < length).ok_or_else(|| outside(index, length))
    }

    /// Can this array hold this item?
    unsafe fn item_fits(&self, array: *const u64, item: Any) -> Result<(), String> {
        let (tag, name) = match kind(unsafe { *array }) {
            INT_ARRAY | SHARED_INTS => (INT, "int"),
            FLOAT_ARRAY | SHARED_FLOATS => (FLOAT, "float"),
            SHARED_BOOLS => (BOOL, "bool"),
            _ => return Ok(()),
        };
        if item.tag == tag { Ok(()) } else { Err(wrong_item(name, &self.describe(item))) }
    }

    unsafe fn index(&mut self, array: Any, index: Any) -> Result<Any, String> {
        unsafe {
            match length_of(array) {
                Some(length) => {
                    let place = self.place(index, length)?;
                    Ok(item_at(array.address().unwrap(), place))
                }
                None if index.tag == INT && matches!(array.kind(), OBJECT | RECORD) => {
                    let name = (index.payload as i64).to_string();
                    Ok(self.property(array, &name)?.unwrap_or(Any::NIL))
                }
                None => Ok(Any::NIL),
            }
        }
    }

    unsafe fn push(&mut self) -> Result<(), String> {
        unsafe {
            let (array, item) = (self.arg(0), self.arg(1));
            let kind_of = array.kind();
            if !matches!(kind_of, ARRAY | INT_ARRAY | FLOAT_ARRAY) {
                return Err(format!("can't push to {}", self.describe(array)));
            }
            let mut array = array.address().unwrap();
            self.item_fits(array, item)?;
            let length = *array.add(1) as usize;
            let words = if kind_of == ARRAY { 2 } else { 1 };
            if length == *(*array.add(2) as *const u64).add(1) as usize {
                let room = (length * 2).max(4);
                self.reserve(START + room * words * 8)?;
                array = self.arg(0).address().unwrap();
                let items = self.alloc(header(if words == 2 { ITEMS } else { WORDS }, 0), START + room * words * 8);
                *items.add(1) = room as u64;
                std::ptr::copy_nonoverlapping(items_at(array), items.add(2), length * words);
                std::ptr::write_bytes(items.add(2 + length * words), 0, (room - length) * words);
                *array.add(2) = items as u64;
            }
            let item = self.arg(1);
            if words == 2 {
                items_at(array).add(2 * length).cast::<Any>().write(item);
            } else {
                *items_at(array).add(length) = item.payload;
            }
            *array.add(1) = length as u64 + 1;
            Ok(())
        }
    }

    /// Needs `OPTION_ROOM` reserved bytes.
    unsafe fn option(&mut self, shapes: u32, item: Option<Any>) -> Any {
        let shape = if item.is_some() { shapes >> 16 } else { shapes & 0xffff };
        let object = self.alloc(header(OBJECT, shape), if item.is_some() { 24 } else { 8 });
        if let Some(item) = item {
            unsafe { object.add(1).cast::<Any>().write(item) };
        }
        Any::object(object)
    }

    /// Needs `OPTION_ROOM` reserved bytes. An error is a text that the last `reserve` didn't move.
    unsafe fn result(&mut self, shapes: u32, item: Result<Any, Any>) -> Any {
        let (shape, item) = match item {
            Ok(item) => (shapes >> 16, item),
            Err(error) => (shapes & 0xffff, error),
        };
        let object = self.alloc(header(OBJECT, shape), OPTION_ROOM);
        unsafe { object.add(1).cast::<Any>().write(item) };
        Any::object(object)
    }

    /// The property of a value, if it has it.
    unsafe fn property(&mut self, value: Any, name: &str) -> Result<Option<Any>, String> {
        unsafe {
            let Some(object) = value.address() else {
                return Ok(match (value.tag, name) {
                    (FLOAT, "is_nan") => Some(Any::bool(f64::from_bits(value.payload).is_nan())),
                    (FLOAT, "is_infinite") => Some(Any::bool(f64::from_bits(value.payload).is_infinite())),
                    _ => None,
                });
            };
            match kind(*object) {
                OBJECT => {
                    let runtime = self.runtime;
                    let shape = &runtime.shapes.shapes[id(*object) as usize];
                    if let Some(slot) = shape.field(name) {
                        return Ok(Some(slot_at(object, slot)));
                    }
                    if let Some(variant) = shape.variant_name() {
                        match name {
                            "@" => return self.text(&shape.layout.name).map(Some),
                            "@@" => return self.text(variant).map(Some),
                            _ => {}
                        }
                        let index = name.strip_prefix("@payload_").unwrap_or(name).parse::<usize>();
                        if let Some(slot) = index.ok().and_then(|index| shape.slots.get(index)) {
                            return Ok(Some(slot_at(object, slot)));
                        }
                    }
                    let types = &self.bytecode.object_inits;
                    let Some((_, methods)) = types.iter().find(|(ty, _)| *ty == shape.layout.name) else {
                        return Ok(None);
                    };
                    let Some(value) = methods.read().unwrap().get_property(name) else {
                        return Ok(None);
                    };
                    // The compiler leaves functions that look up a method by name to the interpreter.
                    self.import(&value)
                        .unwrap_or_else(|| Err(format!("'{}' has no native form", name)))
                        .map(Some)
                }
                RECORD => Ok(field_of(object, name).map(|slot| any_at(slot))),
                // Through the VM's own form: a struct inside is a new view of the block.
                SHARED_STRUCT => match self.export(value) {
                    Value::SharedStruct(view) => match view.get(name) {
                        Some(field) => self.import(&field).unwrap_or(Err(String::new())).map(Some),
                        None => Ok(None),
                    },
                    _ => Ok(None),
                },
                _ if name == "length" => Ok(match kind(*object) {
                    TEXT => Some(Any { tag: INT, payload: *object.add(1) }),
                    _ => length_of(value).map(|length| Any::int(length as i64)),
                }),
                _ => Ok(None),
            }
        }
    }

    unsafe fn set_property(&mut self, name: &str) -> Result<(), String> {
        unsafe {
            let (target, value) = (self.arg(0), self.arg(1));
            match target.kind() {
                OBJECT => {
                    let object = target.address().unwrap();
                    let runtime = self.runtime;
                    let shape = &runtime.shapes.shapes[id(*object) as usize];
                    match shape.field(name) {
                        Some(slot) if self.admits(value, &slot.ty) => {
                            let at = object.add(slot.offset / 8);
                            match slot_kind(&slot.ty) {
                                SlotKind::Any => at.cast::<Any>().write(value),
                                _ => *at = value.payload,
                            }
                        }
                        _ => {
                            let refused = shape.layout.check_write(name, &self.export(value));
                            return refused.and(Err(format!("can't change '{}'", name)));
                        }
                    }
                }
                SHARED_STRUCT => {
                    if let Value::SharedStruct(view) = self.export(target) {
                        view.set(name, &self.export(value))?;
                    }
                }
                RECORD => {
                    if let Some(slot) = field_of(target.address().unwrap(), name) {
                        slot.cast::<Any>().write(value);
                        return Ok(());
                    }
                    let fields = *target.address().unwrap().add(1) as usize;
                    let room = 2 * (fields + 1);
                    self.reserve(text_size(name.len()) + START + room * 16)?;
                    let text = self.write_text(&[name], name.len());
                    let items = self.alloc(header(ITEMS, 0), START + room * 16);
                    *items.add(1) = room as u64;
                    let (record, value) = (self.arg(0).address().unwrap(), self.arg(1));
                    std::ptr::copy_nonoverlapping(items_at(record), items.add(2), fields * 4);
                    items.add(2 + fields * 4).cast::<Any>().write(text);
                    items.add(4 + fields * 4).cast::<Any>().write(value);
                    *record.add(1) = fields as u64 + 1;
                    *record.add(2) = items as u64;
                }
                _ => {}
            }
            Ok(())
        }
    }

    /// `==`. Objects and functions are equal only to themselves, arrays to arrays with equal items.
    unsafe fn equal(&self, left: Any, right: Any) -> bool {
        // Pairs that were already met count as equal, so arrays that contain themselves end too.
        let mut met = HashSet::new();
        let mut waiting = vec![(left, right)];
        while let Some((left, right)) = waiting.pop() {
            if left.tag != right.tag {
                return false;
            }
            if left.tag == FLOAT {
                if f64::from_bits(left.payload) != f64::from_bits(right.payload) {
                    return false;
                }
                continue;
            }
            if left.payload == right.payload {
                continue;
            }
            let (Some(l), Some(r)) = (left.address(), right.address()) else {
                return false;
            };
            unsafe {
                if kind(*l) != kind(*r) {
                    return false;
                }
                let length = *l.add(1);
                match kind(*l) {
                    // The same block: the VM's `==` asks whether they are the same shared value.
                    kind if is_shared(kind) => {
                        if length != *r.add(1) || (kind == SHARED_STRUCT && *l.add(3) != *r.add(3)) {
                            return false;
                        }
                    }
                    TEXT if text_at(l) == text_at(r) => {}
                    INT_ARRAY | FLOAT_ARRAY | ARRAY if length == *r.add(1) => {
                        let (l_items, r_items) = (items_at(l), items_at(r));
                        let length = length as usize;
                        match kind(*l) {
                            ARRAY => {
                                if met.insert((left.payload, right.payload)) {
                                    waiting.extend(
                                        (0..length).map(|i| (any_at(l_items.add(2 * i)), any_at(r_items.add(2 * i)))),
                                    );
                                }
                            }
                            INT_ARRAY => {
                                if (0..length).any(|i| *l_items.add(i) != *r_items.add(i)) {
                                    return false;
                                }
                            }
                            _ => {
                                let float = |items: *mut u64, i| f64::from_bits(*items.add(i));
                                if (0..length).any(|i| float(l_items, i) != float(r_items, i)) {
                                    return false;
                                }
                            }
                        }
                    }
                    _ => return false,
                }
            }
        }
        true
    }
}

/// Room for an option that holds an item.
const OPTION_ROOM: usize = 24;

/// The length of an array of any kind.
unsafe fn length_of(array: Any) -> Option<usize> {
    unsafe {
        match array.kind() {
            ARRAY | INT_ARRAY | FLOAT_ARRAY => Some(*array.address()?.add(1) as usize),
            SHARED_INTS | SHARED_FLOATS | SHARED_BOOLS => Some(*array.address()?.add(2) as usize),
            _ => None,
        }
    }
}

/// An item of an array of any kind. `place` must be inside.
unsafe fn item_at(array: *const u64, place: usize) -> Any {
    unsafe {
        match kind(*array) {
            ARRAY => any_at(items_at(array).add(2 * place)),
            INT_ARRAY => Any { tag: INT, payload: *items_at(array).add(place) },
            FLOAT_ARRAY => Any { tag: FLOAT, payload: *items_at(array).add(place) },
            SHARED_INTS => Any { tag: INT, payload: shared_item(array, place).load(SeqCst) },
            SHARED_BOOLS => Any::bool(shared_item(array, place).load(SeqCst) != 0),
            _ => Any { tag: FLOAT, payload: shared_item(array, place).load(SeqCst) },
        }
    }
}

unsafe fn shared_item<'a>(array: *const u64, place: usize) -> &'a AtomicU64 {
    unsafe { &*(*array.add(1) as *const AtomicU64).add(place) }
}

/// The slot of a record's field.
unsafe fn field_of(record: *const u64, name: &str) -> Option<*mut u64> {
    unsafe {
        (0..*record.add(1) as usize)
            .map(|i| items_at(record).add(4 * i))
            .find(|field| text_at(*field.add(1) as *const u64) == name)
            .map(|field| field.add(2))
    }
}
