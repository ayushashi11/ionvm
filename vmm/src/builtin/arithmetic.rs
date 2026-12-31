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
        _ => items(Opcode::Add, left, right),
    }
}

pub fn sub(left: &Value, right: &Value) -> Option<Value> {
    match (left, right) {
        (Value::Int(a), Value::Int(b)) => Some(Value::Int(a.wrapping_sub(*b))),
        (Value::Int(a), Value::Float(b)) => Some(Value::Float(*a as f64 - b)),
        (Value::Float(a), Value::Int(b)) => Some(Value::Float(a - *b as f64)),
        (Value::Float(a), Value::Float(b)) => Some(Value::Float(a - b)),
        _ => items(Opcode::Sub, left, right),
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
        _ => items(Opcode::Mul, left, right),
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
        _ => items(Opcode::Div, left, right),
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
        _ => items(Opcode::Rem, left, right),
    }
}

/// Arithmetic on arrays of numbers goes item by item, and stops where the shorter one ends. The
/// optimizer picks the same functions when it knows the types beforehand.
fn items(opcode: Opcode, left: &Value, right: &Value) -> Option<Value> {
    use crate::vm::simd;
    let ints = |items| Some(Value::IntArray(Arc::new(RwLock::new(items))));
    let floats = |items| Some(Value::FloatArray(Arc::new(RwLock::new(items))));
    match (left, right) {
        (Value::IntArray(left), Value::IntArray(right)) => {
            let (left, right) = (left.read().unwrap().clone(), right.read().unwrap());
            ints(match opcode {
                Opcode::Add => simd::simd_vadd_i(&left, &right),
                Opcode::Sub => simd::simd_vsub_i(&left, &right),
                Opcode::Mul => simd::simd_vmul_i(&left, &right),
                Opcode::Div => simd::simd_vdiv_i(&left, &right),
                Opcode::Rem => simd::simd_vrem_i(&left, &right),
                _ => return None,
            })
        }
        (Value::IntArray(left), Value::Int(right)) => {
            let left = left.read().unwrap();
            ints(match opcode {
                Opcode::Add => simd::simd_vadd_ic(&left, *right),
                Opcode::Sub => simd::simd_vsub_ic(&left, *right),
                Opcode::Mul => simd::simd_vmul_ic(&left, *right),
                Opcode::Div => simd::simd_vdiv_ic(&left, *right),
                Opcode::Rem => simd::simd_vrem_ic(&left, *right),
                _ => return None,
            })
        }
        (Value::FloatArray(left), Value::FloatArray(right)) => {
            let (left, right) = (left.read().unwrap().clone(), right.read().unwrap());
            floats(match opcode {
                Opcode::Add => simd::simd_vadd_f(&left, &right),
                Opcode::Sub => simd::simd_vsub_f(&left, &right),
                Opcode::Mul => simd::simd_vmul_f(&left, &right),
                Opcode::Div => simd::simd_vdiv_f(&left, &right),
                _ => return None,
            })
        }
        _ => None,
    }
}

pub fn neg(val: &Value) -> Option<Value> {
    match val {
        Value::Int(a) => Some(Value::Int(a.wrapping_neg())),
        Value::Float(a) => Some(Value::Float(-a)),
        _ => None,
    }
}

/// What a general instruction gives for two values. `None` if it divides an int by zero.
pub fn general(opcode: Opcode, left: &Value, right: &Value) -> Option<Value> {
    use super::{comparisons as compare, logical};
    let bool = |result: Option<bool>| Some(Value::Bool(result.unwrap_or(false)));
    let result = match (opcode, left, right) {
        (Opcode::Div | Opcode::Rem, Value::Int(_), Value::Int(0)) => return None,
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
    Some(result.unwrap_or(Value::Nil))
}
