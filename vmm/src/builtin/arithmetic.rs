use std::sync::{Arc, RwLock};

use crate::bytecode::opcode::Opcode;
use crate::lang::types::Value;

pub fn add(left: &Value, right: &Value) -> Option<Value> {
    match (left, right) {
        (Value::Int(a), Value::Int(b)) => Some(Value::Int(a.wrapping_add(*b))),
        (Value::Int(a), Value::Float(b)) => Some(Value::Float(*a as f64 + b)),
        (Value::Float(a), Value::Int(b)) => Some(Value::Float(a + *b as f64)),
        (Value::Float(a), Value::Float(b)) => Some(Value::Float(a + b)),
        (Value::String(a), Value::String(b)) => {
            let mut s = String::with_capacity(a.len() + b.len());
            s.push_str(a);
            s.push_str(b);
            Some(Value::String(s))
        }
        _ => None,
    }
}

pub fn sub(left: &Value, right: &Value) -> Option<Value> {
    match (left, right) {
        (Value::Int(a), Value::Int(b)) => Some(Value::Int(a.wrapping_sub(*b))),
        (Value::Int(a), Value::Float(b)) => Some(Value::Float(*a as f64 - b)),
        (Value::Float(a), Value::Int(b)) => Some(Value::Float(a - *b as f64)),
        (Value::Float(a), Value::Float(b)) => Some(Value::Float(a - b)),
        _ => None,
    }
}

pub fn mul(left: &Value, right: &Value) -> Option<Value> {
    match (left, right) {
        (Value::Int(a), Value::Int(b)) => Some(Value::Int(a.wrapping_mul(*b))),
        (Value::Int(a), Value::Float(b)) => Some(Value::Float(*a as f64 * b)),
        (Value::Float(a), Value::Int(b)) => Some(Value::Float(a * *b as f64)),
        (Value::Float(a), Value::Float(b)) => Some(Value::Float(a * b)),
        (Value::String(s), Value::Int(n)) if *n >= 0 => {
            // More than this can't be allocated.
            let fits = s.len().checked_mul(*n as usize).is_some_and(|length| length <= u32::MAX as usize);
            fits.then(|| Value::String(s.repeat(*n as usize)))
        }
        _ => None,
    }
}

pub fn div(left: &Value, right: &Value) -> Option<Value> {
    match (left, right) {
        (Value::Int(a), Value::Int(b)) => {
            if *b == 0 {
                None
            } else {
                Some(Value::Int(a.wrapping_div(*b)))
            }
        }
        (Value::Int(a), Value::Float(b)) => {
            if *b == 0.0 {
                None
            } else {
                Some(Value::Float(*a as f64 / b))
            }
        }
        (Value::Float(a), Value::Int(b)) => {
            if *b == 0 {
                None
            } else {
                Some(Value::Float(a / *b as f64))
            }
        }
        (Value::Float(a), Value::Float(b)) => {
            if *b == 0.0 {
                None
            } else {
                Some(Value::Float(a / b))
            }
        }
        _ => None,
    }
}

pub fn rem(left: &Value, right: &Value) -> Option<Value> {
    match (left, right) {
        (Value::Int(a), Value::Int(b)) => {
            if *b == 0 {
                None
            } else {
                Some(Value::Int(a.wrapping_rem(*b)))
            }
        }
        (Value::Float(a), Value::Float(b)) => {
            if *b == 0.0 {
                None
            } else {
                Some(Value::Float(a % b))
            }
        }
        _ => None,
    }
}

/// Arithmetic on arrays of numbers goes item by item, as it would on the numbers themselves. Either
/// side can be a single number instead, which goes with every item. Ints and floats mix the way
/// single numbers do: a float on either side makes the result floats.
///
/// `None` if these aren't arrays of numbers. An error ends the process, as it does for single
/// numbers: two arrays of different lengths, and an int divided by zero.
///
/// The optimizer's vector instructions come here too, so both engines and every path agree.
pub fn items(opcode: Opcode, left: &Value, right: &Value) -> Option<Result<Value, String>> {
    if !matches!(opcode, Opcode::Add | Opcode::Sub | Opcode::Mul | Opcode::Div | Opcode::Rem) {
        return None;
    }
    let (left, right) = (read(left)?, read(right)?);
    let (Some(length), other) = (left.len(), right.len()) else {
        // A single number on the left, and an array (or nothing) on the right.
        let length = right.len()?;
        return Some(each(opcode, &left, &right, length));
    };
    if let Some(other) = other {
        if other != length {
            return Some(Err(format!("the arrays have different lengths, {} and {}", length, other)));
        }
    }
    Some(each(opcode, &left, &right, length))
}

fn read(value: &Value) -> Option<Guard<'_>> {
    Some(match value {
        Value::IntArray(items) => Guard::Ints(items.read().unwrap_or_else(|p| p.into_inner())),
        Value::FloatArray(items) => Guard::Floats(items.read().unwrap_or_else(|p| p.into_inner())),
        Value::Int(n) => Guard::Int(*n),
        Value::Float(n) => Guard::Float(*n),
        _ => return None,
    })
}

/// One side of `items`: an array, read in place, or a single number.
enum Guard<'a> {
    Ints(std::sync::RwLockReadGuard<'a, Vec<i64>>),
    Floats(std::sync::RwLockReadGuard<'a, Vec<f64>>),
    Int(i64),
    Float(f64),
}

impl Guard<'_> {
    fn len(&self) -> Option<usize> {
        match self {
            Guard::Ints(items) => Some(items.len()),
            Guard::Floats(items) => Some(items.len()),
            _ => None,
        }
    }

    fn is_int(&self) -> bool {
        matches!(self, Guard::Ints(_) | Guard::Int(_))
    }

    fn int(&self, i: usize) -> i64 {
        match self {
            Guard::Ints(items) => items[i],
            Guard::Int(n) => *n,
            _ => unreachable!(),
        }
    }

    fn float(&self, i: usize) -> f64 {
        match self {
            Guard::Ints(items) => items[i] as f64,
            Guard::Floats(items) => items[i],
            Guard::Int(n) => *n as f64,
            Guard::Float(n) => *n,
        }
    }
}

fn each(opcode: Opcode, left: &Guard, right: &Guard, length: usize) -> Result<Value, String> {
    if left.is_int() && right.is_int() {
        let mut items = Vec::with_capacity(length);
        for i in 0..length {
            let (a, b) = (left.int(i), right.int(i));
            items.push(match opcode {
                Opcode::Add => a.wrapping_add(b),
                Opcode::Sub => a.wrapping_sub(b),
                Opcode::Mul => a.wrapping_mul(b),
                _ if b == 0 => return Err("division by zero".to_string()),
                Opcode::Div => a.wrapping_div(b),
                _ => a.wrapping_rem(b),
            });
        }
        return Ok(Value::IntArray(Arc::new(RwLock::new(items))));
    }
    let items = (0..length).map(|i| {
        let (a, b) = (left.float(i), right.float(i));
        match opcode {
            Opcode::Add => a + b,
            Opcode::Sub => a - b,
            Opcode::Mul => a * b,
            Opcode::Div => a / b,
            _ => a % b,
        }
    });
    Ok(Value::FloatArray(Arc::new(RwLock::new(items.collect()))))
}

pub fn neg(val: &Value) -> Option<Value> {
    match val {
        Value::Int(a) => Some(Value::Int(a.wrapping_neg())),
        Value::Float(a) => Some(Value::Float(-a)),
        _ => None,
    }
}

/// What a general instruction gives for two values. An error ends the process.
pub fn general(opcode: Opcode, left: &Value, right: &Value) -> Result<Value, String> {
    use super::{comparisons as compare, logical};
    if let Some(result) = items(opcode, left, right) {
        return result;
    }
    let bool = |result: Option<bool>| Ok(Value::Bool(result.unwrap_or(false)));
    let result = match (opcode, left, right) {
        (Opcode::Div | Opcode::Rem, Value::Int(_), Value::Int(0)) => return Err("division by zero".to_string()),
        (Opcode::Add, ..) => add(left, right),
        (Opcode::Sub, ..) => sub(left, right),
        (Opcode::Mul, ..) => mul(left, right),
        (Opcode::Div, Value::Float(a), Value::Float(b)) => Some(Value::Float(a / b)),
        (Opcode::Div, Value::Int(a), Value::Float(b)) => Some(Value::Float(*a as f64 / b)),
        (Opcode::Div, Value::Float(a), Value::Int(b)) => Some(Value::Float(a / *b as f64)),
        (Opcode::Div, ..) => div(left, right),
        (Opcode::Rem, ..) => rem(left, right),
        (Opcode::Lt, ..) => return bool(compare::less_than(left, right)),
        (Opcode::Le, ..) => return bool(compare::less_equal(left, right)),
        (Opcode::Gt, ..) => return bool(compare::greater_than(left, right)),
        (Opcode::Ge, ..) => return bool(compare::greater_equal(left, right)),
        (Opcode::And, ..) => logical::and(left, right),
        (Opcode::Or, ..) => logical::or(left, right),
        _ => None,
    };
    Ok(result.unwrap_or(Value::Nil))
}
