//! Native code for functions that only use numbers and booleans.
//!
//! `compile` turns checked functions into machine code when a program loads. An `Activation` is one
//! running call: it has its own stack, so it can stop halfway, let another process run, and carry on
//! later on any worker thread.
//!
//! Rules this module keeps:
//! - Only integers, floats and booleans cross between native code and the VM. No address does.
//! - Native code writes only to its own stack and to the few fields of its `Context`.
//! - No Rust code runs on a native stack. To yield or fail, native code switches back to the worker's
//!   stack and leaves a status in the `Context`.
//! - A process that fails or is dropped just gives up its stack. Nothing on it needs cleaning up.

mod compile;
mod stack;
mod switch;

use std::sync::Arc;

use crate::bytecode::instruction::Bytecode;
use crate::bytecode::types::{Ty, describe};
use crate::lang::types::Value;
use stack::StackPool;
pub(crate) use stack::Stack;

/// How a native call left its stack.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq)]
enum Status {
    Yielded = 0,
    Finished = 1,
    Failed = 2,
}

/// What native code and the VM share. Native code reaches the fields by offset.
#[repr(C)]
struct Context {
    /// What is left of this turn.
    reductions: i64,
    /// The lowest stack address a function may start at.
    stack_limit: usize,
    status: u32,
    /// The place in `NativeProgram::errors`, when `status` is `Failed`.
    error: u32,
    /// The tag of the value that failed a cast.
    error_tag: u64,
    /// Where the native stack was left, and where the worker's was.
    native_sp: usize,
    host_sp: usize,
    pid: i64,
    args: *const u64,
    result: u64,
}

/// The tag of a value kept in an `any` register.
fn tag(ty: &Ty) -> Option<i64> {
    match ty {
        Ty::Nil => Some(0),
        Ty::Int => Some(1),
        Ty::Float => Some(2),
        Ty::Bool => Some(3),
        _ => None,
    }
}

fn to_bits(value: &Value, ty: &Ty) -> Option<u64> {
    match (value, ty) {
        (Value::Nil, Ty::Nil) => Some(0),
        (Value::Int(n), Ty::Int) => Some(*n as u64),
        (Value::Float(n), Ty::Float) => Some(n.to_bits()),
        (Value::Bool(b), Ty::Bool) => Some(*b as u64),
        _ => None,
    }
}

fn from_bits(bits: u64, tag: u64) -> Value {
    match tag {
        1 => Value::Int(bits as i64),
        2 => Value::Float(f64::from_bits(bits)),
        3 => Value::Bool(bits & 1 != 0),
        _ => Value::Nil,
    }
}

/// Why native code ended its process.
#[derive(Clone, Debug, PartialEq)]
enum Failure {
    Trap(String),
    Cast { function: String, expected: String },
    DivisionByZero { function: String },
    StackOverflow { function: String },
}

impl Failure {
    fn message(&self, tag: u64) -> String {
        match self {
            Failure::Trap(message) => message.clone(),
            Failure::Cast { function, expected } => {
                format!("in '{}': expected {}, got {}", function, expected, describe(&from_bits(0, tag)))
            }
            Failure::DivisionByZero { function } => division_by_zero(function),
            Failure::StackOverflow { function } => {
                format!("in '{}': out of stack, the recursion is too deep", function)
            }
        }
    }
}

pub fn division_by_zero(function: &str) -> String {
    format!("in '{}': division by zero", function)
}

type EntryFn = unsafe extern "C" fn(*mut Context);

struct Entry {
    run: EntryFn,
    params: Vec<Ty>,
    ret_tag: u64,
}

/// The machine code of a program.
pub struct NativeProgram {
    entries: Vec<Option<Entry>>,
    failures: Vec<Failure>,
    /// Functions that stay in the interpreter, each with the reason.
    skipped: Vec<(String, String)>,
    stacks: Arc<StackPool>,
    /// Owns the memory that `entries` points into.
    _code: compile::Code,
}

impl NativeProgram {
    /// Compile every function of a checked file that qualifies.
    ///
    /// The caller must have run `verify` on this exact bytecode, because the compiler relies on it.
    pub(crate) fn compile(bytecode: &Bytecode) -> Result<Self, String> {
        if !cfg!(all(target_arch = "x86_64", target_os = "linux")) {
            return Err("native code needs Linux on x86-64".to_string());
        }
        if bytecode.layouts.is_none() {
            return Err("native code needs a file with types".to_string());
        }
        compile::compile(bytecode)
    }

    pub fn is_native(&self, function: usize) -> bool {
        self.entries.get(function).is_some_and(Option::is_some)
    }

    pub fn native_count(&self) -> usize {
        self.entries.iter().flatten().count()
    }

    pub fn skipped(&self) -> &[(String, String)] {
        &self.skipped
    }

    /// Start a call. `None` if the function isn't native.
    pub(crate) fn start(
        &self,
        function: usize,
        args: &[Value],
        pid: usize,
    ) -> Option<Result<Activation, String>> {
        let entry = self.entries.get(function)?.as_ref()?;
        let bits: Option<Vec<u64>> = (args.len() == entry.params.len())
            .then(|| args.iter().zip(&entry.params).map(|(value, ty)| to_bits(value, ty)).collect())
            .flatten();
        let Some(args) = bits else {
            return Some(Err("a native function got arguments of the wrong type".to_string()));
        };
        let context = Context {
            reductions: 0,
            stack_limit: 0,
            status: Status::Yielded as u32,
            error: 0,
            error_tag: 0,
            native_sp: 0,
            host_sp: 0,
            pid: pid as i64,
            args: args.as_ptr(),
            result: 0,
        };
        Some(Ok(Activation {
            context: Box::into_raw(Box::new(context)),
            _args: args,
            stack: None,
            run: entry.run,
            ret_tag: entry.ret_tag,
        }))
    }
}

/// How a turn of native code ended.
pub(crate) enum Outcome {
    /// The turn is used up. The call carries on when it is resumed.
    Yielded,
    Finished(Value),
    Failed(String),
}

/// One running call of a native function.
pub struct Activation {
    /// Owned. It is a raw pointer because the native stack keeps a copy of it.
    context: *mut Context,
    /// `context.args` points into this.
    _args: Vec<u64>,
    /// Taken when the call first runs, so a process that waits for its first turn holds no stack.
    stack: Option<Stack>,
    run: EntryFn,
    ret_tag: u64,
}

// SAFETY: the raw pointers point to memory this value owns, and the code they lead to doesn't use
// anything that belongs to a thread.
unsafe impl Send for Activation {}

impl std::fmt::Debug for Activation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Activation").field("started", &self.stack.is_some()).finish()
    }
}

impl Drop for Activation {
    fn drop(&mut self) {
        // SAFETY: `start` made it with `Box::into_raw`, and the native stack that points to it is
        // never resumed again.
        drop(unsafe { Box::from_raw(self.context) });
    }
}

impl Activation {
    /// Run until the call ends or `reductions` is used up.
    ///
    /// `program` must be the one that started this call. The call starts on the `spare` stack if there
    /// is one, and leaves its own there when it finishes.
    pub(crate) fn resume(
        &mut self,
        program: &NativeProgram,
        reductions: &mut usize,
        spare: &mut Option<Stack>,
    ) -> Outcome {
        let context = self.context;
        // SAFETY (for every use of `context` here): it is valid until this value is dropped, and only
        // the native code that `enter` runs uses it at the same time.
        if self.stack.is_none() {
            let stack = match spare.take().map_or_else(|| program.stacks.take(), Ok) {
                Ok(stack) => stack,
                Err(message) => return Outcome::Failed(message),
            };
            // SAFETY: also, nobody else uses this stack.
            unsafe {
                (*context).stack_limit = stack.limit();
                (*context).native_sp = switch::prepare(stack.top(), context, self.run);
            }
            self.stack = Some(stack);
        }
        // SAFETY: also, `native_sp` is where `prepare` or the last switch left this stack. The code it
        // runs is alive, because `program` owns it.
        let (left, status) = unsafe {
            (*context).reductions = *reductions as i64;
            (*context).status = Status::Yielded as u32;
            switch::enter(context);
            ((*context).reductions, (*context).status)
        };
        *reductions = left.max(0) as usize;
        if status == Status::Finished as u32 {
            *spare = self.stack.take();
            Outcome::Finished(from_bits(unsafe { (*context).result }, self.ret_tag))
        } else if status == Status::Failed as u32 {
            let (error, tag) = unsafe { ((*context).error, (*context).error_tag) };
            Outcome::Failed(program.failures[error as usize].message(tag))
        } else {
            Outcome::Yielded
        }
    }
}
