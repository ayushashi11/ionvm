//! How objects look in a process's heap.
//!
//! Every object starts with a header word, and takes a whole number of 8-byte words. The header
//! holds the kind and an id. An `any` slot takes two words: a tag, and the value's bits or address.
//!
//! | Kind | Words after the header |
//! | --- | --- |
//! | text | length in bytes, the bytes |
//! | items | room, then an `any` slot for each item |
//! | words | room, then a word for each number |
//! | array, int array, float array | length, address of its items or words |
//! | object | a slot for each field, as its `Shape` says |
//! | record | number of fields, address of items that hold name, value, name, value... |
//! | function | index of the function, `this` as an `any` slot, address of the captured values |
//! | shared ints, shared floats, shared bools | address of the shared block, length |
//! | sync | address of the `Arc<Sync>` it holds |
//! | shared struct (the id is the layout's) | address of the shared block, its length, first word of the struct |

use crate::bytecode::types::{Layout, LayoutKind, Ty};
use std::sync::Arc;

pub(super) const TEXT: u64 = 1;
pub(super) const ITEMS: u64 = 2;
pub(super) const WORDS: u64 = 3;
pub(super) const ARRAY: u64 = 4;
pub(super) const INT_ARRAY: u64 = 5;
pub(super) const FLOAT_ARRAY: u64 = 6;
pub(super) const OBJECT: u64 = 7;
pub(super) const RECORD: u64 = 8;
pub(super) const FUNCTION: u64 = 9;
pub(super) const SHARED_INTS: u64 = 10;
pub(super) const SHARED_FLOATS: u64 = 11;
pub(super) const SHARED_BOOLS: u64 = 12;
pub(super) const SHARED_STRUCT: u64 = 13;
/// A shared cell, signal, claim or write guard (`lang::sync`): one counted pointer, held like a
/// shared block and released when the collector drops the object or the process ends.
pub(super) const SYNC: u64 = 14;

/// Is an object of this kind a shared block's holder?
pub(super) const fn is_shared(kind: u64) -> bool {
    matches!(kind, SHARED_INTS | SHARED_FLOATS | SHARED_BOOLS | SHARED_STRUCT)
}

/// Tags of `any` slots.
pub(super) const NIL: u64 = 0;
pub(super) const INT: u64 = 1;
pub(super) const FLOAT: u64 = 2;
pub(super) const BOOL: u64 = 3;
/// The payload is the address of an object. The object's header says what it is.
pub(super) const REF: u64 = 4;

/// The size of an array object, a function and a shared array.
pub(super) const ARRAY_SIZE: usize = 24;
pub(super) const RECORD_SIZE: usize = 24;
pub(super) const FUNCTION_SIZE: usize = 40;
pub(super) const SHARED_SIZE: usize = 24;
pub(super) const SHARED_STRUCT_SIZE: usize = 32;
/// What comes before the contents of a text, items or words.
pub(super) const START: usize = 16;

/// The lowest bit is 0 in a header. The collector sets it when the word is the object's new address.
pub(super) const fn header(kind: u64, id: u32) -> u64 {
    kind << 1 | (id as u64) << 16
}

pub(super) const fn kind(header: u64) -> u64 {
    header >> 1 & 0x7f
}

pub(super) const fn id(header: u64) -> u32 {
    (header >> 16) as u32
}

/// What a slot of a declared type holds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum SlotKind {
    /// A number, a bool or nil.
    Word,
    Ref,
    Any,
}

pub(super) fn slot_kind(ty: &Ty) -> SlotKind {
    match ty {
        Ty::Any => SlotKind::Any,
        Ty::Nil | Ty::Int | Ty::Float | Ty::Bool => SlotKind::Word,
        _ => SlotKind::Ref,
    }
}

/// The tag that a value of this type gets in an `any` slot.
pub(super) fn tag_of(ty: &Ty) -> u64 {
    match ty {
        Ty::Nil => NIL,
        Ty::Int => INT,
        Ty::Float => FLOAT,
        Ty::Bool => BOOL,
        _ => REF,
    }
}

#[derive(Clone, Debug)]
pub(super) struct Slot {
    /// From the start of the object.
    pub offset: usize,
    pub ty: Ty,
}

/// How the instances of a struct, or of one variant of an enum, are laid out.
#[derive(Debug)]
pub(super) struct Shape {
    pub layout: Arc<Layout>,
    /// The place of the variant in its enum.
    pub variant: Option<usize>,
    pub slots: Vec<Slot>,
    pub size: usize,
}

impl Shape {
    fn new<'a>(layout: &Arc<Layout>, variant: Option<usize>, types: impl Iterator<Item = &'a Ty>) -> Shape {
        let mut size = 8;
        let slots = types
            .map(|ty| {
                let offset = size;
                size += if *ty == Ty::Any { 16 } else { 8 };
                Slot { offset, ty: ty.clone() }
            })
            .collect();
        Shape { layout: Arc::clone(layout), variant, slots, size }
    }

    pub fn variant_name(&self) -> Option<&str> {
        match (&self.layout.kind, self.variant) {
            (LayoutKind::Enum(variants), Some(variant)) => Some(&variants[variant].0),
            _ => None,
        }
    }

    /// The slot of a struct's field.
    pub fn field(&self, name: &str) -> Option<&Slot> {
        match &self.layout.kind {
            LayoutKind::Struct(fields) => {
                fields.iter().position(|(field, _)| field == name).map(|i| &self.slots[i])
            }
            LayoutKind::Enum(_) => None,
        }
    }
}

/// The shapes of a program. The id in an object's header is an index into `shapes`.
#[derive(Debug, Default)]
pub(super) struct Shapes {
    pub shapes: Vec<Shape>,
    /// The first shape of each layout, and one entry for the end.
    first: Vec<usize>,
}

impl Shapes {
    pub fn new(layouts: &[Arc<Layout>]) -> Shapes {
        let mut shapes = Vec::new();
        let mut first = Vec::new();
        for layout in layouts {
            first.push(shapes.len());
            match &layout.kind {
                LayoutKind::Struct(fields) => {
                    shapes.push(Shape::new(layout, None, fields.iter().map(|(_, ty)| ty)));
                }
                LayoutKind::Enum(variants) => {
                    for (i, (_, payload)) in variants.iter().enumerate() {
                        shapes.push(Shape::new(layout, Some(i), payload.iter()));
                    }
                }
            }
        }
        first.push(shapes.len());
        Shapes { shapes, first }
    }

    /// The ids of a layout's shapes: one for a struct, one for each variant of an enum.
    /// The layout of this id.
    pub fn layout(&self, layout: u32) -> &Arc<Layout> {
        &self.shapes[self.of_layout(layout).start].layout
    }

    pub fn of_layout(&self, layout: u32) -> std::ops::Range<usize> {
        self.first[layout as usize]..self.first[layout as usize + 1]
    }

    /// The shape of a variant, by name.
    pub fn of_variant(&self, layout: u32, variant: &str) -> Option<usize> {
        self.of_layout(layout).find(|id| self.shapes[*id].variant_name() == Some(variant))
    }
}

/// Does an object with this header have this type? Not for functions, whose types aren't in the
/// header.
pub(super) fn header_fits(shapes: &Shapes, header: u64, ty: &Ty) -> bool {
    match ty {
        Ty::Named(layout) => kind(header) == OBJECT && shapes.of_layout(*layout).contains(&(id(header) as usize)),
        Ty::SharedStruct(layout) => header == self::header(SHARED_STRUCT, *layout),
        _ => kind_of(ty) == Some(kind(header)),
    }
}

/// The kind of the objects of a type, if the kind says it all.
pub(super) fn kind_of(ty: &Ty) -> Option<u64> {
    Some(match ty {
        Ty::Text => TEXT,
        Ty::Array => ARRAY,
        Ty::IntArray => INT_ARRAY,
        Ty::FloatArray => FLOAT_ARRAY,
        Ty::SharedInts => SHARED_INTS,
        Ty::SharedFloats => SHARED_FLOATS,
        Ty::SharedBools => SHARED_BOOLS,
        _ => return None,
    })
}
