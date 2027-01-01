//! Shared arrays: numbers that several processes can read and write at the same time.
//!
//! They live outside every process's memory and are freed when nobody holds them any more. Every
//! read and write is atomic, so an item is never half written, and all processes see them happen in
//! one order. Two writes to one item can still overwrite each other; `add` and `swap_if` can't.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

/// The items as bits. The type of the value that holds the block says if they are ints or floats.
#[derive(Clone, Debug)]
pub struct Shared(Arc<[AtomicU64]>);

impl Shared {
    pub fn from_ints(items: &[i64]) -> Shared {
        Shared(items.iter().map(|item| AtomicU64::new(*item as u64)).collect())
    }

    pub fn from_floats(items: &[f64]) -> Shared {
        Shared(items.iter().map(|item| AtomicU64::new(item.to_bits())).collect())
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Are these the same block, and not just equal ones?
    pub fn is(&self, other: &Shared) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn load(&self, place: usize) -> u64 {
        self.0[place].load(SeqCst)
    }

    pub fn store(&self, place: usize, bits: u64) {
        self.0[place].store(bits, SeqCst);
    }

    /// Add to an int, and return what it was.
    pub fn add_int(&self, place: usize, n: i64) -> i64 {
        self.0[place].fetch_add(n as u64, SeqCst) as i64
    }

    /// Add to a float, and return what it was.
    pub fn add_float(&self, place: usize, n: f64) -> f64 {
        let add = |bits| Some((f64::from_bits(bits) + n).to_bits());
        f64::from_bits(self.0[place].try_update(SeqCst, SeqCst, add).unwrap_or_default())
    }

    /// Store `new` if the item still has exactly these bits. Returns whether it did.
    pub fn swap_if(&self, place: usize, expected: u64, new: u64) -> bool {
        self.0[place].compare_exchange(expected, new, SeqCst, SeqCst).is_ok()
    }

    /// Give up this handle for an address and a length. Only `from_raw` can free it after that.
    pub(crate) fn into_raw(self) -> (*const AtomicU64, usize) {
        let length = self.0.len();
        (Arc::into_raw(self.0).cast(), length)
    }

    /// # Safety
    /// The parts must come from one `into_raw`, and be used here only once.
    pub(crate) unsafe fn from_raw(items: *const AtomicU64, length: usize) -> Shared {
        Shared(unsafe { Arc::from_raw(std::ptr::slice_from_raw_parts(items, length)) })
    }
}

/// The word that holds `value` as an item or field of type `ty`: an int, a float or a bool.
pub fn to_word(ty: &crate::bytecode::types::Ty, value: &crate::lang::types::Value) -> Result<u64, String> {
    use crate::bytecode::types::Ty;
    use crate::lang::types::Value;
    match (ty, value) {
        (Ty::Int, Value::Int(n)) => Ok(*n as u64),
        (Ty::Float, Value::Float(n)) => Ok(n.to_bits()),
        (Ty::Bool, Value::Bool(b)) => Ok(*b as u64),
        (ty, value) => Err(format!("expected {ty}, got {}", crate::bytecode::types::describe(value))),
    }
}

/// The value of a word of type `ty`.
pub fn from_word(ty: &crate::bytecode::types::Ty, bits: u64) -> crate::lang::types::Value {
    use crate::bytecode::types::Ty;
    use crate::lang::types::Value;
    match ty {
        Ty::Float => Value::Float(f64::from_bits(bits)),
        Ty::Bool => Value::Bool(bits != 0),
        _ => Value::Int(bits as i64),
    }
}

/// Where the fields of a shared struct are in its block. A field that is a struct has its own
/// fields in the block too, one word after another, so `line.start.x` is one word.
#[derive(Debug)]
pub struct SharedShape {
    pub layout: std::sync::Arc<crate::bytecode::types::Layout>,
    pub fields: Vec<SharedField>,
    /// How many words a value takes.
    pub words: usize,
}

#[derive(Debug)]
pub struct SharedField {
    pub name: String,
    /// The first word, from the start of the struct.
    pub at: usize,
    pub kind: FieldKind,
}

#[derive(Debug)]
pub enum FieldKind {
    /// An int, a float or a bool.
    Word(crate::bytecode::types::Ty),
    Struct(std::sync::Arc<SharedShape>),
}

impl SharedShape {
    /// The shape of a struct type. Fails unless every field is an int, a float, a bool or a struct
    /// of them.
    pub fn new(
        layouts: &[std::sync::Arc<crate::bytecode::types::Layout>],
        id: u32,
    ) -> Result<std::sync::Arc<SharedShape>, String> {
        Self::make(layouts, id, &mut Vec::new())
    }

    fn make(
        layouts: &[std::sync::Arc<crate::bytecode::types::Layout>],
        id: u32,
        inside: &mut Vec<u32>,
    ) -> Result<std::sync::Arc<SharedShape>, String> {
        use crate::bytecode::types::{LayoutKind, Ty};
        let layout = layouts.get(id as usize).ok_or_else(|| format!("type #{id} doesn't exist"))?;
        let LayoutKind::Struct(fields) = &layout.kind else {
            return Err(format!("{} can't be shared: only a struct can", layout.name));
        };
        // A struct can't hold itself; it would never end.
        if inside.contains(&id) {
            return Err(format!("{} can't be shared: it holds itself", layout.name));
        }
        inside.push(id);
        let mut shape = SharedShape { layout: layout.clone(), fields: Vec::new(), words: 0 };
        for (name, ty) in fields {
            let kind = match ty {
                Ty::Int | Ty::Float | Ty::Bool => FieldKind::Word(ty.clone()),
                Ty::Named(inner) => FieldKind::Struct(Self::make(layouts, *inner, inside)?),
                ty => {
                    return Err(format!(
                        "{} can't be shared: only fields of int, float, bool and structs of them can, but '{}' is {}",
                        layout.name, name, ty
                    ));
                }
            };
            let words = match &kind {
                FieldKind::Word(_) => 1,
                FieldKind::Struct(inner) => inner.words,
            };
            shape.fields.push(SharedField { name: name.clone(), at: shape.words, kind });
            shape.words += words;
        }
        inside.pop();
        Ok(std::sync::Arc::new(shape))
    }

    pub fn field(&self, name: &str) -> Option<&SharedField> {
        self.fields.iter().find(|field| field.name == name)
    }

    /// The words of a struct value, in order.
    pub fn words_of(&self, value: &crate::lang::types::Value, words: &mut Vec<u64>) -> Result<(), String> {
        use crate::lang::types::Value;
        let wrong = || format!("{} isn't a {}", crate::bytecode::types::describe(value), self.layout.name);
        let Value::Object(object) = value else { return Err(wrong()) };
        let object = object.read().unwrap();
        if !object.layout.as_ref().is_some_and(|own| own.id == self.layout.id) {
            return Err(wrong());
        }
        for field in &self.fields {
            let item = object.properties.get(&field.name).map(|p| p.value.clone()).unwrap_or(Value::Nil);
            match &field.kind {
                FieldKind::Word(ty) => words.push(to_word(ty, &item).map_err(|e| format!("field '{}': {e}", field.name))?),
                FieldKind::Struct(inner) => inner.words_of(&item, words)?,
            }
        }
        Ok(())
    }
}

/// A shared struct, or a struct inside one: its block, where it starts, and its shape.
#[derive(Clone, Debug)]
pub struct SharedView {
    pub block: Shared,
    pub at: usize,
    pub shape: std::sync::Arc<SharedShape>,
}

impl SharedView {
    /// Copy a struct value into a new block.
    pub fn share(value: &crate::lang::types::Value, shape: &std::sync::Arc<SharedShape>) -> Result<SharedView, String> {
        let mut words = Vec::with_capacity(shape.words);
        shape.words_of(value, &mut words)?;
        let block = Shared(words.into_iter().map(AtomicU64::new).collect());
        Ok(SharedView { block, at: 0, shape: shape.clone() })
    }

    pub fn name(&self) -> &str {
        &self.shape.layout.name
    }

    /// Are these the same struct of the same block?
    pub fn is(&self, other: &SharedView) -> bool {
        self.block.is(&other.block) && self.at == other.at && self.shape.layout.id == other.shape.layout.id
    }

    /// A field. A struct inside is a view of the same block, so changes through it are shared too.
    pub fn get(&self, name: &str) -> Option<crate::lang::types::Value> {
        use crate::lang::types::Value;
        let field = self.shape.field(name)?;
        Some(match &field.kind {
            FieldKind::Word(ty) => from_word(ty, self.block.load(self.at + field.at)),
            FieldKind::Struct(inner) => {
                Value::SharedStruct(SharedView { block: self.block.clone(), at: self.at + field.at, shape: inner.clone() })
            }
        })
    }

    /// Change a field. Each word is written atomically; a struct field is written one word after
    /// another, so another process can see some of its words changed and not yet the others.
    pub fn set(&self, name: &str, value: &crate::lang::types::Value) -> Result<(), String> {
        let field = self.shape.field(name).ok_or_else(|| format!("shared {} has no field '{}'", self.name(), name))?;
        match &field.kind {
            FieldKind::Word(ty) => {
                let bits = to_word(ty, value).map_err(|e| format!("field '{name}': {e}"))?;
                self.block.store(self.at + field.at, bits);
            }
            FieldKind::Struct(inner) => {
                let mut words = Vec::with_capacity(inner.words);
                match value {
                    // From another shared struct: its words as they are now.
                    crate::lang::types::Value::SharedStruct(from) if from.shape.layout.id == inner.layout.id => {
                        words.extend((0..inner.words).map(|i| from.block.load(from.at + i)));
                    }
                    value => inner.words_of(value, &mut words).map_err(|e| format!("field '{name}': {e}"))?,
                }
                for (i, bits) in words.into_iter().enumerate() {
                    self.block.store(self.at + field.at + i, bits);
                }
            }
        }
        Ok(())
    }

    /// The word of a number or bool field, and its type: for `add` and `swap_if`.
    pub fn word(&self, name: &str) -> Result<(usize, &crate::bytecode::types::Ty), String> {
        match self.shape.field(name).map(|field| (field.at, &field.kind)) {
            Some((at, FieldKind::Word(ty))) => Ok((self.at + at, ty)),
            Some(_) => Err(format!("'{name}' is a struct: name one of its fields")),
            None => Err(format!("shared {} has no field '{}'", self.name(), name)),
        }
    }

    /// The fields and their values, for printing and copying.
    pub fn fields(&self) -> Vec<(String, crate::lang::types::Value)> {
        self.shape.fields.iter().map(|field| (field.name.clone(), self.get(&field.name).unwrap())).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn additions_from_many_threads_all_count() {
        let shared = Shared::from_floats(&[0.0]);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| (0..1000).for_each(|_| { let _ = shared.add_float(0, 1.0); }));
            }
        });
        assert_eq!(f64::from_bits(shared.load(0)), 4000.0);
    }

    #[test]
    fn a_raw_handle_keeps_the_block_alive() {
        let shared = Shared::from_ints(&[7, 8]);
        let (items, length) = shared.clone().into_raw();
        drop(shared);
        let shared = unsafe { Shared::from_raw(items, length) };
        assert_eq!((shared.load(1), shared.len()), (8, 2));
        assert!(shared.swap_if(0, 7, 9) && !shared.swap_if(0, 7, 1));
        assert_eq!(shared.add_int(0, 1), 9);
    }
}
