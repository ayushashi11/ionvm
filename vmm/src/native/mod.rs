//! Native code for checked functions.
//!
//! `compile` turns functions into machine code when a program loads. An `Activation` is one running
//! call: it has its own stack and its own heap, so it can stop halfway, let another process run, and
//! carry on later on any worker thread.
//!
//! Rules this module keeps:
//! - Values are copied on their way in and out (`values`). No address crosses, in either direction.
//! - Native code writes only to its own stack, its own heap, shared arrays and its `Context`.
//! - No Rust code runs on a native stack. To yield, fail or ask for help, native code switches back
//!   to the worker's stack and leaves a status in the `Context`.
//! - A process that fails or is dropped just gives up its stack and heap.

mod compile;
mod heap;
mod help;
mod plan;
mod shape;
mod stack;
mod switch;
mod translate;
mod values;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, RwLock};

use crate::bytecode::instruction::Bytecode;
use crate::bytecode::types::Ty;
use crate::lang::copy::COPIED_PER_REDUCTION;
use crate::lang::types::{Function, Value};
use heap::{Free, Heap};
use stack::StackPool;
pub(crate) use stack::Stack;
pub(crate) use help::MailboxOp;
use values::{Any, Machine, Runtime};

/// The most values that native code can pass to the VM at once.
const ARGS: usize = 32;

/// How a native call left its stack.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq)]
enum Status {
    Yielded = 0,
    Finished = 1,
    Failed = 2,
    /// The VM must do something, see `help`.
    Help = 3,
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
    /// The kind of help, a number that belongs to it, and the function that asks.
    help: u32,
    extra: u32,
    function: u32,
    /// How many of the arguments below are in use.
    count: u32,
    /// The free part of the heap.
    free: Free,
    /// Where the native stack was left, and where the worker's was.
    native_sp: usize,
    host_sp: usize,
    pid: i64,
    /// The arguments of a call from the VM, of a request for help, or of a failure, and the result.
    /// Each has a tag, and its bits or its address. The other of the two is 0, so the collector
    /// never takes a number for an address.
    tags: [u64; ARGS],
    bits: [u64; ARGS],
    refs: [u64; ARGS],
}

/// Objects that belong to the program and never change or move.
#[derive(Default)]
struct Static(Box<[u64]>);

impl Static {
    fn address(&self) -> u64 {
        self.0.as_ptr() as u64
    }
}

/// Why native code ended its process.
#[derive(Clone, Debug, PartialEq)]
enum Failure {
    Trap(String),
    /// `value`: it has the wrong type.
    Cast { function: String, expected: String },
    /// `value`: the function can't take it as its argument of this number.
    Argument { index: usize, function: String, expected: String },
    MissingObject { function: String },
    DivisionByZero { function: String },
    StackOverflow { function: String },
    /// `index, length`
    Outside { function: String },
    /// Only in checking mode: an address didn't lead to an object of the right type.
    Damaged { function: String },
}

impl Failure {
    /// `describe` says what the value that native code passed is.
    fn message(&self, describe: impl Fn() -> String, numbers: (i64, usize)) -> String {
        match self {
            Failure::Trap(message) => message.clone(),
            Failure::Cast { function, expected } => {
                format!("in '{}': expected {}, got {}", function, expected, describe())
            }
            Failure::Argument { index, function, expected } => {
                format!("argument {} of '{}' must be {}, got {}", index, function, expected, describe())
            }
            Failure::MissingObject { function } => {
                format!("'{}' was called without the object it belongs to", function)
            }
            Failure::DivisionByZero { function } => division_by_zero(function),
            Failure::StackOverflow { function } => {
                format!("in '{}': out of stack, the recursion is too deep", function)
            }
            Failure::Outside { function } => {
                format!("in '{}': {}", function, crate::builtin::arrays::outside(numbers.0, numbers.1))
            }
            Failure::Damaged { function } => format!("IonVM bug: in '{}': memory is damaged", function),
        }
    }
}

pub fn division_by_zero(function: &str) -> String {
    format!("in '{}': division by zero", function)
}

type EntryFn = unsafe extern "C" fn(*mut Context);

struct Entry {
    run: EntryFn,
    /// The type of `this`, if the function uses it.
    this: Option<Ty>,
    captures: bool,
    params: Vec<Ty>,
}

/// How a function is called as a value. Native code finds it by the function's index.
#[repr(C)]
#[derive(Clone, Copy)]
struct Callable {
    /// Null if the function can't be a value.
    code: *const u8,
    params: u64,
}

// SAFETY: nothing changes a program after it is compiled, and its addresses lead to memory it owns.
unsafe impl Send for NativeProgram {}
unsafe impl Sync for NativeProgram {}

/// The machine code of a program.
pub struct NativeProgram {
    entries: Vec<Option<Entry>>,
    failures: Vec<Failure>,
    /// Functions that stay in the interpreter, each with the reason.
    skipped: Vec<(String, String)>,
    stacks: Arc<StackPool>,
    runtime: Runtime,
    checking: bool,
    /// Native code holds the addresses of both.
    _callables: Box<[Callable]>,
    _statics: Vec<Static>,
    /// Owns the memory that `entries` points into.
    _code: compile::Code,
}

impl NativeProgram {
    /// Compile every function of a checked file that qualifies.
    ///
    /// The caller must have run `verify` on this exact bytecode, because the compiler relies on it.
    ///
    /// With `checking`, native code collects garbage at every allocation, and checks every address
    /// before it uses it. This is slow. It is for finding mistakes in this module.
    pub(crate) fn compile(bytecode: &Bytecode, checking: bool) -> Result<Self, String> {
        if !cfg!(all(target_arch = "x86_64", target_os = "linux")) {
            return Err("native code needs Linux on x86-64".to_string());
        }
        if bytecode.layouts.is_none() {
            return Err("native code needs a file with types".to_string());
        }
        compile::compile(bytecode, checking)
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

    /// Start a call. `None` if the function isn't native, or if it can't take these values: then the
    /// interpreter runs it.
    ///
    /// Arrays and objects can only go in if they are `private`, which means that nobody else holds
    /// them. Otherwise the caller could see that the function works on a copy.
    pub(crate) fn start(
        &self,
        bytecode: &Bytecode,
        function: usize,
        value: Option<&Arc<RwLock<Function>>>,
        args: &[Value],
        pid: usize,
        private: bool,
    ) -> Option<Result<Activation, String>> {
        let entry = self.entries.get(function)?.as_ref()?;
        let mut given = Vec::with_capacity(args.len() + 2);
        let mut types = Vec::with_capacity(args.len() + 2);
        if let Some(this) = &entry.this {
            let bound = value.and_then(|value| value.read().unwrap().bound_this.clone());
            given.push(bound.unwrap_or(Value::Nil));
            types.push(this);
        }
        if entry.captures {
            let captured = value.and_then(|value| value.read().unwrap().closure_env.clone());
            given.push(Value::Array(captured.unwrap_or_default()));
            types.push(&Ty::Array);
        }
        given.extend_from_slice(args);
        types.extend(&entry.params);
        let crosses = |value: &Value| {
            private
                || Any::plain(value).is_some()
                || matches!(
                    value,
                    Value::String(_)
                        | Value::SharedInts(_)
                        | Value::SharedFloats(_)
                        | Value::SharedBools(_)
                        | Value::SharedStruct(..)
                )
        };
        if given.len() != types.len() || !given.iter().all(crosses) {
            return None;
        }

        let context = Context {
            reductions: 0,
            stack_limit: 0,
            status: Status::Yielded as u32,
            error: 0,
            help: 0,
            extra: 0,
            function: 0,
            count: 0,
            free: Free { next: 0, end: 0 },
            native_sp: 0,
            host_sp: 0,
            pid: pid as i64,
            tags: [0; ARGS],
            bits: [0; ARGS],
            refs: [0; ARGS],
        };
        let mut call = Activation {
            context: Box::into_raw(Box::new(context)),
            heap: Heap::new(self.checking),
            stack: None,
            run: entry.run,
            receiving: false,
            scan_waiting: None,
            sync_pending: None,
        };
        let mut machine = call.machine(self, bytecode);
        if given.iter().all(|value| Any::plain(value).is_some()) {
            for (i, value) in given.iter().enumerate() {
                machine.set(i, Any::plain(value)?);
            }
        } else {
            // In one piece, so that what the arguments share stays shared.
            let all = match machine.import(&Value::Array(Arc::new(RwLock::new(given))))? {
                Ok(all) => all.address()?,
                Err(message) => return Some(Err(message)),
            };
            for i in 0..types.len() {
                // SAFETY: `all` is a new array with this many items.
                machine.set(i, unsafe { values::any_at(values::items_at(all).add(2 * i)) });
            }
        }
        for (i, ty) in types.iter().enumerate() {
            let value = machine.arg(i);
            if !machine.admits(value, ty) {
                return None;
            }
        }
        Some(Ok(call))
    }
}

/// How a turn of native code ended.
pub(crate) enum Outcome {
    /// The turn is used up. The call carries on when it is resumed.
    Yielded,
    Finished(Value),
    Failed(String),
    /// Native code needs the VM. The VM does it and hands the answer to `Activation::give` before it
    /// resumes this call.
    Needs(Need),
}

/// What native code asks the VM to do, with values that are already copies.
pub(crate) enum Need {
    /// Run a function that stays interpreted. The answer is its result.
    Call { function: usize, args: Vec<Value> },
    /// The answer is nil.
    Send { pid: Value, message: Value },
    /// Start a process with the function `function`, or, if it is `None`, with the function value
    /// that comes first in `args`. The answer is its pid.
    Spawn { function: Option<usize>, args: Vec<Value> },
    /// The answer is the next message.
    Receive,
    /// A step of a selective receive. The answer is what the interpreter's instruction gives, or
    /// nil; `Wait` can wait first.
    Mailbox { op: help::MailboxOp, args: Vec<Value> },
    /// A shared-memory built-in, which parks the process if it has to wait and then runs again.
    Sync { name: String, args: Vec<Value> },
}

/// One running call of a native function.
pub struct Activation {
    /// Owned. It is a raw pointer because the native stack keeps a copy of it.
    context: *mut Context,
    heap: Heap,
    /// Taken when the call first runs, so a process that waits for its first turn holds no stack.
    stack: Option<Stack>,
    run: EntryFn,
    /// Waiting for a message, which `Need::Receive` asked for.
    pub(crate) receiving: bool,
    /// Waiting in a selective receive, with its `after`: `Need::Mailbox` with `MailboxOp::Wait`.
    pub(crate) scan_waiting: Option<Option<i64>>,
    /// A shared-memory built-in that had to wait: it runs again when the process wakes.
    pub(crate) sync_pending: Option<(String, Vec<Value>)>,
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
    fn machine<'a>(&'a mut self, program: &'a NativeProgram, bytecode: &'a Bytecode) -> Machine<'a> {
        Machine { context: self.context, heap: &mut self.heap, runtime: &program.runtime, bytecode, copied: 0 }
    }

    /// The request for the VM that native code made, if it made one. Takes its arguments.
    fn need(machine: &mut Machine, help: u32, extra: u32) -> Option<Need> {
        use help::Help;
        let kind = [Help::Call, Help::Send, Help::Spawn, Help::Receive, Help::Mailbox, Help::Sync]
            .into_iter()
            .find(|kind| *kind as u32 == help)?;
        // Every value that goes to the VM is copied, apart from texts, numbers and shared arrays,
        // which stay the same values.
        let count = machine.count();
        let args: Vec<Any> = (0..count).map(|i| machine.arg(i)).collect();
        let mut args = machine.export_all(&args);
        machine.set_count(0);
        Some(match kind {
            Help::Call => Need::Call { function: extra as usize, args },
            Help::Send => {
                let message = args.pop().unwrap_or(Value::Nil);
                Need::Send { pid: args.pop().unwrap_or(Value::Nil), message }
            }
            Help::Spawn => Need::Spawn { function: (extra != u32::MAX).then_some(extra as usize), args },
            Help::Mailbox => Need::Mailbox { op: help::MailboxOp::ALL[extra as usize], args },
            Help::Sync => Need::Sync { name: machine.runtime.names[extra as usize].clone(), args },
            _ => Need::Receive,
        })
    }

    /// Hand over the answer to what `Outcome::Needs` asked for. `what` names it in an error.
    pub(crate) fn give(
        &mut self,
        program: &NativeProgram,
        bytecode: &Bytecode,
        value: &Value,
        ty: &Ty,
        what: &str,
    ) -> Result<(), String> {
        let mut machine = self.machine(program, bytecode);
        let answer = match Any::plain(value) {
            Some(answer) => answer,
            None => match machine.import(value) {
                Some(answer) => answer?,
                None => return Err(format!("{} gave a value native code can't hold", what)),
            },
        };
        if !machine.admits(answer, ty) {
            return Err(format!("{} must give {}, got {}", what, ty, machine.describe(answer)));
        }
        machine.set(0, answer);
        Ok(())
    }

    /// Run until the call ends or `reductions` is used up.
    ///
    /// `program` must be the one that started this call. The call starts on the `spare` stack if there
    /// is one, and leaves its own there when it finishes.
    pub(crate) fn resume(
        &mut self,
        program: &NativeProgram,
        bytecode: &Bytecode,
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
        unsafe { (*context).reductions = *reductions as i64 };
        loop {
            // SAFETY: also, `native_sp` is where `prepare` or the last switch left this stack. The code
            // it runs is alive, because `program` owns it.
            let status = unsafe {
                (*context).status = Status::Yielded as u32;
                switch::enter(context);
                (*context).status
            };
            *reductions = unsafe { (*context).reductions }.max(0) as usize;
            if status == Status::Yielded as u32 {
                return Outcome::Yielded;
            }
            if status == Status::Finished as u32 {
                *spare = self.stack.take();
                let mut machine = self.machine(program, bytecode);
                let result = machine.arg(0);
                return Outcome::Finished(machine.export(result));
            }
            let (error, help, extra, function) =
                unsafe { ((*context).error, (*context).help, (*context).extra, (*context).function) };
            let mut machine = self.machine(program, bytecode);
            if status == Status::Help as u32 {
                if let Some(need) = Self::need(&mut machine, help, extra) {
                    return Outcome::Needs(need);
                }
            }
            if status == Status::Failed as u32 {
                let (value, length) = (machine.arg(0), machine.arg(1));
                let numbers = (value.payload as i64, length.payload as usize);
                let failure = &program.failures[error as usize];
                return Outcome::Failed(failure.message(|| machine.describe(value), numbers));
            }
            // A mistake in the VM's own code ends only the process that ran into it.
            match catch_unwind(AssertUnwindSafe(|| machine.help(help, extra, function))) {
                Ok(Ok(())) => {}
                Ok(Err(message)) => return Outcome::Failed(message),
                Err(_) => return Outcome::Failed("IonVM bug: a request from native code failed".to_string()),
            }
            let cost = machine.copied / (8 * COPIED_PER_REDUCTION);
            unsafe { (*context).reductions -= cost as i64 };
        }
    }
}
