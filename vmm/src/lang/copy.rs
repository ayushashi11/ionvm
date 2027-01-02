//! Copying values for another process.
//!
//! Processes share nothing that can change. What one process gives another is copied: the arrays,
//! structs, enums and closures in it, and everything they lead to. Two references to one array
//! still lead to one array in the copy. Type objects stay shared, because a loaded program can't
//! change them, and so do shared arrays, because that is what they are for.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use crate::lang::types::{Function, Object, Value};

/// What a copy costs: one reduction for every this many values or 8-byte words.
pub const COPIED_PER_REDUCTION: usize = 64;

/// Copy a value. Also returns its size, in values and 8-byte words.
pub fn copy_value(value: &Value) -> (Value, usize) {
    let (copy, size, _) = copy_message(value);
    (copy, size)
}

/// A copy to send to another process, and the handles in it, which move with it.
pub fn copy_message(value: &Value) -> (Value, usize, Vec<Arc<crate::lang::handle::Handle>>) {
    let mut copier = Copier::default();
    let copy = copier.value(value);
    // The parts wait in a list, so a very deep value can't overflow the stack.
    while let Some(part) = copier.waiting.pop() {
        copier.fill(part);
    }
    (copy, copier.size, copier.handles)
}

/// A new container that is still empty, and the one to copy from.
enum Part {
    Array(Arc<RwLock<Vec<Value>>>, Arc<RwLock<Vec<Value>>>),
    Object(Arc<RwLock<Object>>, Arc<RwLock<Object>>),
    Function(Arc<RwLock<Function>>, Arc<RwLock<Function>>),
}

#[derive(Default)]
struct Copier {
    /// The copy of each container seen so far, by address.
    copies: HashMap<usize, Value>,
    waiting: Vec<Part>,
    size: usize,
    handles: Vec<Arc<crate::lang::handle::Handle>>,
}

impl Copier {
    fn value(&mut self, value: &Value) -> Value {
        self.size += 1;
        let address = match value {
            Value::String(text) => {
                self.size += text.len() / 8;
                return value.clone();
            }
            Value::Array(items) => Arc::as_ptr(items) as usize,
            Value::IntArray(items) => Arc::as_ptr(items) as usize,
            Value::FloatArray(items) => Arc::as_ptr(items) as usize,
            Value::Object(object) if object.read().unwrap().locked => return value.clone(),
            Value::Object(object) => Arc::as_ptr(object) as usize,
            Value::Function(function) => Arc::as_ptr(function) as usize,
            Value::Handle(handle) => {
                self.handles.push(Arc::clone(handle));
                return value.clone();
            }
            _ => return value.clone(),
        };
        if let Some(copy) = self.copies.get(&address) {
            return copy.clone();
        }
        let copy = match value {
            Value::Array(items) => self.items(items),
            Value::IntArray(items) => {
                let items = items.read().unwrap().clone();
                self.size += items.len();
                Value::IntArray(Arc::new(RwLock::new(items)))
            }
            Value::FloatArray(items) => {
                let items = items.read().unwrap().clone();
                self.size += items.len();
                Value::FloatArray(Arc::new(RwLock::new(items)))
            }
            Value::Object(from) => {
                let object = Object::new(from.read().unwrap().prototype.clone());
                let to = Arc::new(RwLock::new(object));
                self.waiting.push(Part::Object(Arc::clone(from), Arc::clone(&to)));
                Value::Object(to)
            }
            Value::Function(from) => {
                let to = Arc::new(RwLock::new(from.read().unwrap().clone()));
                self.waiting.push(Part::Function(Arc::clone(from), Arc::clone(&to)));
                Value::Function(to)
            }
            _ => return value.clone(),
        };
        self.copies.insert(address, copy.clone());
        copy
    }

    fn items(&mut self, from: &Arc<RwLock<Vec<Value>>>) -> Value {
        let to = Arc::default();
        self.waiting.push(Part::Array(Arc::clone(from), Arc::clone(&to)));
        Value::Array(to)
    }

    // The new containers aren't visible to anyone yet, and no lock on an old one is held while
    // another is taken.
    fn fill(&mut self, part: Part) {
        match part {
            Part::Array(from, to) => {
                let items = from.read().unwrap().clone();
                *to.write().unwrap() = items.iter().map(|item| self.value(item)).collect();
            }
            Part::Object(from, to) => {
                let mut object = from.read().unwrap().clone();
                for property in object.properties.values_mut().chain(object.indexed.iter_mut().flatten()) {
                    property.value = self.value(&property.value);
                }
                *to.write().unwrap() = object;
            }
            Part::Function(from, to) => {
                let (this, env) = {
                    let function = from.read().unwrap();
                    (function.bound_this.clone(), function.closure_env.clone())
                };
                let this = this.map(|this| self.value(&this));
                // Closures that share captured variables still share them in the copy.
                let env = env.map(|env| match self.value(&Value::Array(env)) {
                    Value::Array(env) => env,
                    _ => unreachable!("an array copies to an array"),
                });
                let mut function = to.write().unwrap();
                function.bound_this = this;
                function.closure_env = env;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::types::{FunctionType, Protection};

    fn array(items: Vec<Value>) -> Value {
        Value::Array(Arc::new(RwLock::new(items)))
    }

    fn items(value: &Value) -> Vec<Value> {
        let Value::Array(items) = value else { panic!("not an array") };
        items.read().unwrap().clone()
    }

    #[test]
    fn a_copy_shares_no_array_with_the_original() {
        let numbers = Value::IntArray(Arc::new(RwLock::new(vec![1, 2])));
        let original = array(vec![numbers.clone(), numbers.clone(), Value::String("a".into())]);
        let (copy, _) = copy_value(&original);
        let Value::IntArray(numbers) = &numbers else { unreachable!() };
        numbers.write().unwrap()[0] = 9;

        let copied = items(&copy);
        let (Value::IntArray(a), Value::IntArray(b)) = (&copied[0], &copied[1]) else { panic!() };
        assert_eq!(*a.read().unwrap(), [1, 2]);
        assert!(Arc::ptr_eq(a, b), "one array stays one array");
        assert_eq!(copied[2], Value::String("a".into()));
    }

    #[test]
    fn a_frozen_value_is_handed_on_as_it_is() {
        let frozen = crate::lang::frozen::freeze(&array(vec![Value::Int(1), array(vec![Value::Int(2)])])).unwrap();
        let (copy, _) = copy_value(&frozen);
        let (Value::Frozen(a), Value::Frozen(b)) = (&frozen, &copy) else { panic!() };
        assert!(Arc::ptr_eq(a, b), "sending a frozen array copies nothing");
    }

    #[test]
    fn a_value_that_contains_itself_can_be_copied() {
        let mut object = Object::new(None);
        object.set_property("n", Value::Int(1), Protection::Writeable);
        let object = Arc::new(RwLock::new(object));
        let me = Value::Object(Arc::clone(&object));
        object.write().unwrap().set_property("me", me.clone(), Protection::Writeable);

        let (Value::Object(copy), _) = copy_value(&me) else { panic!() };
        assert!(!Arc::ptr_eq(&copy, &object));
        let Some(Value::Object(inner)) = copy.read().unwrap().get_property("me") else { panic!() };
        assert!(Arc::ptr_eq(&copy, &inner));
    }

    #[test]
    fn a_very_deep_value_can_be_copied() {
        let mut list = Value::Nil;
        for _ in 0..200_000 {
            list = array(vec![list]);
        }
        let (copy, size) = copy_value(&list);
        assert!(size >= 200_000);
        // Dropping something this deep would overflow the stack.
        std::mem::forget((list, copy));
    }

    #[test]
    fn closures_that_share_a_variable_still_share_it() {
        let env = Arc::new(RwLock::new(vec![Value::Int(1)]));
        let closure = || {
            let mut function = Function::new("f".into(), vec![], 0, 0, FunctionType::Closure);
            function.closure_env = Some(Arc::clone(&env));
            Value::Function(Arc::new(RwLock::new(function)))
        };
        let copied = items(&copy_value(&array(vec![closure(), closure()])).0);
        let env_of = |value: &Value| {
            let Value::Function(function) = value else { panic!() };
            function.read().unwrap().closure_env.clone().unwrap()
        };
        assert!(Arc::ptr_eq(&env_of(&copied[0]), &env_of(&copied[1])));
        assert!(!Arc::ptr_eq(&env_of(&copied[0]), &env));
    }
}
