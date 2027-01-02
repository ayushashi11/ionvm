//! Checked bytecode to machine code, with Cranelift: one function.
//!
//! Every address of an object is declared to Cranelift. Before each call, Cranelift stores the
//! addresses that are still needed on the stack and notes where, and it reads them back afterwards.
//! So a collection during the call can move the objects. An address that is computed from another,
//! such as that of an item, must not be used across a call.

use std::collections::{HashMap, HashSet};
use std::mem::{offset_of, size_of};
use std::ops::{Deref, DerefMut};

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::immediates::Offset32;
use cranelift_codegen::ir::{
    AbiParam, AtomicRmwOp, Block, BlockArg, FuncRef, InstBuilder, MemFlagsData, TrapCode, Type, Value as Ir,
    types as ir,
};
use cranelift_frontend::{FunctionBuilder, Variable};
use cranelift_jit::JITModule;
use cranelift_module::Module;

use super::compile::{Build, callable_signature, machine_types};
use super::help::{BINARY, Help, MISSING, MailboxOp};
use super::plan::{Method, Plan, Unsupported};
use super::shape::*;
use super::{ARGS, Callable, Context, Failure, Free, Status, switch};
use crate::bytecode::instruction::{Instruction, OperandType};
use crate::bytecode::opcode::Opcode;
use crate::bytecode::types::{FnTypes, LayoutKind, Ty};
use crate::bytecode::verify::target;
use crate::lang::matcher::Pattern;
use crate::lang::types::Value;

const MEMORY: MemFlagsData = MemFlagsData::trusted();

fn field(offset: usize) -> Offset32 {
    Offset32::new(offset as i32)
}

/// A value while a function is compiled. The kind is known, except for `Any`.
#[derive(Clone)]
pub(super) enum Val {
    Nil,
    Int(Ir),
    Float(Ir),
    Bool(Ir),
    /// The address of an object of this type.
    Ref(Ir, Ty),
    /// The tag, the bits of a plain value and the address of an object. The bits or the address is 0,
    /// so that the collector never sees a number.
    Any(Ir, Ir, Ir),
}

/// Writes code for one function. This part doesn't look at bytecode.
pub(super) struct Emitter<'a, 'b> {
    b: FunctionBuilder<'a>,
    module: &'a mut JITModule,
    build: &'a mut Build<'b>,
    context: Ir,
    /// The other parameters of the machine code, in order.
    given: std::vec::IntoIter<Ir>,
    index: usize,
    name: String,
    callees: HashMap<usize, FuncRef>,
}

impl<'a, 'b> Emitter<'a, 'b> {
    pub fn new(
        mut b: FunctionBuilder<'a>,
        module: &'a mut JITModule,
        build: &'a mut Build<'b>,
        index: usize,
    ) -> Self {
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let mut given = b.block_params(entry).to_vec().into_iter();
        let context = given.next().unwrap();
        let name = build.facts.bytecode.functions[index].name.clone();
        Emitter { b, module, build, context, given, index, name, callees: HashMap::new() }
    }

    fn finish(mut self) {
        self.b.seal_all_blocks();
        self.b.finalize(self.module.target_config());
    }

    /// The function that the VM calls: it takes the arguments from the `Context`, makes the call and
    /// puts the result there.
    pub fn entry(mut self, plan: &Plan) -> Result<(), Unsupported> {
        let mut types = Vec::new();
        types.extend(plan.uses_this.then_some(&plan.types.this));
        types.extend(plan.captures().then_some(&Ty::Array));
        types.extend(&plan.types.params);
        let args: Vec<Val> = types.into_iter().enumerate().map(|(i, ty)| self.answer(i, ty)).collect();
        let result = self.call_native(self.index, args, &plan.types.ret);
        self.pass(&[result]);
        self.b.ins().return_(&[]);
        self.finish();
        Ok(())
    }

    /// The function behind a function value. It checks the arguments like `FnTypes::check_call`. The
    /// caller has checked how many there are.
    pub fn callable(mut self, plan: &Plan) -> Result<(), Unsupported> {
        let function = self.given.next().unwrap();
        self.b.declare_value_needs_stack_map(function);
        let given: Vec<Val> = plan.types.params.iter().map(|_| self.parameter(&Ty::Any)).collect();
        let mut args = Vec::new();
        let this = self.load_slot(function, 16, &Ty::Any);
        let failure = Failure::MissingObject { function: self.name.clone() };
        if let Some(this) = self.cast(this, &plan.types.this, failure) {
            args.extend(plan.uses_this.then_some(this));
        }
        if plan.captures() {
            args.push(self.load_slot(function, 32, &Ty::Array));
        }
        let Some(given) = self.check_arguments(given, plan.types, &self.name.clone())? else {
            self.finish();
            return Ok(());
        };
        args.extend(given);
        let result = self.call_native(self.index, args, &plan.types.ret);
        let (tag, payload) = self.pair(result);
        self.b.ins().return_(&[tag, payload]);
        self.finish();
        Ok(())
    }

    /// `None` if one of them never fits, and the call always fails.
    fn check_arguments(&mut self, args: Vec<Val>, types: &FnTypes, function: &str) -> Result<Option<Vec<Val>>, Unsupported> {
        let mut checked = Vec::new();
        for (i, (arg, ty)) in args.into_iter().zip(&types.params).enumerate() {
            let failure = Failure::Argument {
                index: i + 1,
                function: function.to_string(),
                // As `FnTypes::check_call` writes it.
                expected: ty.to_string(),
            };
            let Some(arg) = self.cast(arg, ty, failure) else { return Ok(None) };
            // A cast to `any` leaves the value as it is, but the callee takes it as an `any`.
            checked.push(self.typed(arg, ty)?);
        }
        Ok(Some(checked))
    }

    /// Call a native function whose parameters have exactly the types of `args`.
    fn call_native(&mut self, index: usize, args: Vec<Val>, ret: &Ty) -> Val {
        let mut values = vec![self.context];
        for arg in args {
            self.spread(arg, &mut values);
        }
        let callee = match self.callees.get(&index) {
            Some(callee) => *callee,
            None => {
                let callee = self.module.declare_func_in_func(self.build.ids[&index], self.b.func);
                self.callees.insert(index, callee);
                callee
            }
        };
        let call = self.b.ins().call(callee, &values);
        let mut results = self.b.inst_results(call).to_vec().into_iter();
        self.receive(&mut results, ret)
    }

    /// The machine values that a value is passed in.
    fn spread(&mut self, value: Val, to: &mut Vec<Ir>) {
        match value {
            Val::Nil => {}
            Val::Int(v) | Val::Float(v) | Val::Bool(v) | Val::Ref(v, _) => to.push(v),
            value @ Val::Any(..) => {
                let (tag, payload) = self.pair(value);
                to.extend([tag, payload]);
            }
        }
    }

    /// The opposite of `spread`.
    fn receive(&mut self, from: &mut std::vec::IntoIter<Ir>, ty: &Ty) -> Val {
        let mut values = from.take(machine_types(ty).len());
        match ty {
            Ty::Nil => Val::Nil,
            Ty::Int => Val::Int(values.next().unwrap()),
            Ty::Float => Val::Float(values.next().unwrap()),
            Ty::Bool => Val::Bool(values.next().unwrap()),
            Ty::Any => {
                let (tag, payload) = (values.next().unwrap(), values.next().unwrap());
                self.split(tag, payload)
            }
            ty => self.reference(values.next().unwrap(), ty),
        }
    }

    fn parameter(&mut self, ty: &Ty) -> Val {
        let mut given = std::mem::take(&mut self.given);
        let value = self.receive(&mut given, ty);
        self.given = given;
        value
    }

    // ---- Talking to the VM ----

    fn load(&mut self, ty: Type, offset: usize) -> Ir {
        let context = self.context;
        self.b.ins().load(ty, MEMORY, context, field(offset))
    }

    fn store(&mut self, value: Ir, offset: usize) {
        let context = self.context;
        self.b.ins().store(MEMORY, value, context, field(offset));
    }

    fn store_number(&mut self, value: i64, offset: usize) {
        let value = self.b.ins().iconst(ir::I32, value);
        self.store(value, offset);
    }

    /// Switch to the worker's stack. After a yield, the call returns when the process is resumed.
    fn leave(&mut self) {
        let mut sig = self.module.make_signature();
        sig.params.push(AbiParam::new(ir::I64));
        let sig = self.b.import_signature(sig);
        let leave = self.b.ins().iconst(ir::I64, switch::leave as *const () as i64);
        let context = self.context;
        self.b.ins().call_indirect(sig, leave, &[context]);
    }

    /// Put values where the VM finds them.
    fn pass(&mut self, args: &[Val]) {
        assert!(args.len() <= ARGS);
        for (i, arg) in args.iter().enumerate() {
            let (tag, bits, address) = self.parts(arg.clone());
            self.store(tag, offset_of!(Context, tags) + 8 * i);
            self.store(bits, offset_of!(Context, bits) + 8 * i);
            self.store(address, offset_of!(Context, refs) + 8 * i);
        }
    }

    /// Ask the VM to do something. The answer is in place of the first argument.
    fn help(&mut self, help: Help, extra: u32, args: &[Val]) {
        self.pass(args);
        self.store_number(help as i64, offset_of!(Context, help));
        self.store_number(extra as i64, offset_of!(Context, extra));
        self.store_number(self.index as i64, offset_of!(Context, function));
        self.store_number(args.len() as i64, offset_of!(Context, count));
        self.store_number(Status::Help as i64, offset_of!(Context, status));
        self.leave();
    }

    /// A value that the VM put in the `Context`, whose type is known to be `ty`.
    fn answer(&mut self, i: usize, ty: &Ty) -> Val {
        let bits = offset_of!(Context, bits) + 8 * i;
        let refs = offset_of!(Context, refs) + 8 * i;
        match ty {
            Ty::Nil => Val::Nil,
            Ty::Int => Val::Int(self.load(ir::I64, bits)),
            Ty::Float => Val::Float(self.load(ir::F64, bits)),
            Ty::Bool => Val::Bool(self.load(ir::I8, bits)),
            Ty::Any => {
                let tag = self.load(ir::I64, offset_of!(Context, tags) + 8 * i);
                let bits = self.load(ir::I64, bits);
                let address = self.load(ir::I64, refs);
                self.b.declare_value_needs_stack_map(address);
                Val::Any(tag, bits, address)
            }
            ty => {
                let address = self.load(ir::I64, refs);
                self.reference(address, ty)
            }
        }
    }

    fn ask(&mut self, help: Help, extra: u32, args: &[Val], ty: &Ty) -> Val {
        self.help(help, extra, args);
        self.answer(0, ty)
    }

    /// Take one reduction, and yield if that was the last one.
    fn pay(&mut self) {
        let offset = offset_of!(Context, reductions);
        let left = self.load(ir::I64, offset);
        let left = self.b.ins().iadd_imm_s(left, -1);
        self.store(left, offset);
        let done = self.b.ins().icmp_imm_s(IntCC::SignedLessThanOrEqual, left, 0);
        let (out, on) = self.branch_cold(done);
        self.b.switch_to_block(out);
        self.leave();
        self.b.ins().jump(on, &[]);
        self.b.switch_to_block(on);
    }

    fn pay_and_check_stack(&mut self) {
        let limit = self.load(ir::I64, offset_of!(Context, stack_limit));
        let sp = self.b.ins().get_stack_pointer(ir::I64);
        let full = self.b.ins().icmp(IntCC::UnsignedLessThan, sp, limit);
        let function = self.name.clone();
        self.fail_if(full, Failure::StackOverflow { function }, &[]);
        self.pay();
    }

    /// Branch to a new block that rarely runs, or to a second new block.
    fn branch_cold(&mut self, condition: Ir) -> (Block, Block) {
        let rare = self.b.create_block();
        let usual = self.b.create_block();
        self.b.set_cold_block(rare);
        self.b.ins().brif(condition, rare, &[], usual, &[]);
        (rare, usual)
    }

    /// End the process.
    fn fail(&mut self, failure: Failure, args: &[Val]) {
        let error = self.build.failure(failure);
        self.pass(args);
        self.store_number(error, offset_of!(Context, error));
        self.store_number(Status::Failed as i64, offset_of!(Context, status));
        self.leave();
        self.never();
    }

    /// The VM never comes back here.
    fn never(&mut self) {
        self.b.ins().trap(TrapCode::unwrap_user(1));
    }

    fn fail_if(&mut self, condition: Ir, failure: Failure, args: &[Val]) {
        let (out, on) = self.branch_cold(condition);
        self.b.switch_to_block(out);
        self.fail(failure, args);
        self.b.switch_to_block(on);
    }

    // ---- Values ----

    fn number(&mut self, value: i64) -> Ir {
        self.b.ins().iconst(ir::I64, value)
    }

    fn bool(&mut self, value: bool) -> Ir {
        self.b.ins().iconst(ir::I8, value as i64)
    }

    fn reference(&mut self, address: Ir, ty: &Ty) -> Val {
        self.b.declare_value_needs_stack_map(address);
        Val::Ref(address, ty.clone())
    }

    /// An address that the collector leaves alone.
    fn fixed(&mut self, address: u64, ty: Ty) -> Val {
        Val::Ref(self.number(address as i64), ty)
    }

    fn split(&mut self, tag: Ir, payload: Ir) -> Val {
        let is_ref = self.b.ins().icmp_imm_s(IntCC::Equal, tag, REF as i64);
        let zero = self.number(0);
        let bits = self.b.ins().select(is_ref, zero, payload);
        let address = self.b.ins().select(is_ref, payload, zero);
        self.b.declare_value_needs_stack_map(address);
        Val::Any(tag, bits, address)
    }

    /// Tag, bits and address.
    fn parts(&mut self, value: Val) -> (Ir, Ir, Ir) {
        let zero = self.number(0);
        let (tag, bits, address) = match value {
            Val::Any(tag, bits, address) => return (tag, bits, address),
            Val::Nil => (NIL, zero, zero),
            Val::Int(value) => (INT, value, zero),
            Val::Float(value) => (FLOAT, self.b.ins().bitcast(ir::I64, MemFlagsData::new(), value), zero),
            Val::Bool(value) => (BOOL, self.b.ins().uextend(ir::I64, value), zero),
            Val::Ref(address, _) => (REF, zero, address),
        };
        (self.number(tag as i64), bits, address)
    }

    fn to_any(&mut self, value: Val) -> Val {
        let (tag, bits, address) = self.parts(value);
        Val::Any(tag, bits, address)
    }

    /// Tag and payload, as in an `any` slot.
    fn pair(&mut self, value: Val) -> (Ir, Ir) {
        match value {
            Val::Any(tag, bits, address) => (tag, self.b.ins().bor(bits, address)),
            Val::Ref(address, _) => (self.number(REF as i64), address),
            value => {
                let (tag, bits, _) = self.parts(value);
                (tag, bits)
            }
        }
    }

    /// Use an `any` value as a `ty`, when it is known to be one.
    fn unpack(&mut self, value: Val, ty: &Ty) -> Val {
        let Val::Any(_, bits, address) = value else { return value };
        match ty {
            Ty::Any => value,
            Ty::Nil => Val::Nil,
            Ty::Int => Val::Int(bits),
            Ty::Float => Val::Float(self.b.ins().bitcast(ir::F64, MemFlagsData::new(), bits)),
            Ty::Bool => Val::Bool(self.b.ins().ireduce(ir::I8, bits)),
            ty => Val::Ref(address, ty.clone()),
        }
    }

    /// The value as a `ty`. The checker has made sure that it is one.
    fn typed(&mut self, value: Val, ty: &Ty) -> Result<Val, Unsupported> {
        match (&value, ty) {
            (_, Ty::Any) => Ok(self.to_any(value)),
            (Val::Nil, Ty::Nil) | (Val::Int(_), Ty::Int) | (Val::Float(_), Ty::Float) | (Val::Bool(_), Ty::Bool) => {
                Ok(value)
            }
            (Val::Ref(_, have), want) if have == want => Ok(value),
            _ => Err(format!("has a value of the wrong type where {} is needed", ty)),
        }
    }

    /// Is the header that of a `ty`?
    fn header_is(&mut self, header_word: Ir, ty: &Ty) -> Ir {
        if let Ty::SharedStruct(id) = ty {
            return self.b.ins().icmp_imm_s(IntCC::Equal, header_word, header(SHARED_STRUCT, *id) as i64);
        }
        if let Ty::Named(id) = ty {
            let shapes = self.build.runtime.shapes.of_layout(*id);
            let first = self.number(header(OBJECT, shapes.start as u32) as i64);
            if shapes.len() == 1 {
                return self.b.ins().icmp(IntCC::Equal, header_word, first);
            }
            // The rotation makes any other kind a huge number.
            let distance = self.b.ins().isub(header_word, first);
            let distance = self.b.ins().rotr_imm_s(distance, 16);
            let count = self.number(shapes.len() as i64);
            return self.b.ins().icmp(IntCC::UnsignedLessThan, distance, count);
        }
        let kind = kind_of(ty).unwrap_or(FUNCTION);
        self.b.ins().icmp_imm_s(IntCC::Equal, header_word, header(kind, 0) as i64)
    }

    /// In checking mode, make sure that an address leads to an object of its type.
    fn check_object(&mut self, object: Ir, ty: &Ty) {
        if self.build.checking {
            let header_word = self.b.ins().load(ir::I64, MEMORY, object, field(0));
            let right = self.header_is(header_word, ty);
            let wrong = self.b.ins().bxor_imm_u(right, 1);
            let function = self.name.clone();
            self.fail_if(wrong, Failure::Damaged { function }, &[]);
        }
    }

    /// `None` if the cast always fails.
    fn cast(&mut self, value: Val, ty: &Ty, failure: Failure) -> Option<Val> {
        let is_any = matches!(value, Val::Any(..));
        if *ty == Ty::Any {
            return Some(value);
        }
        if !is_any {
            if self.typed(value.clone(), ty).is_ok() {
                return Some(value);
            }
            if !matches!((&value, ty), (Val::Ref(_, Ty::Fn(_)), Ty::Fn(_))) {
                self.fail(failure, &[value]);
                return None;
            }
        }
        if let Ty::Fn(_) = ty {
            let id = self.build.ty(ty);
            let Val::Bool(right) = self.ask(Help::Admits, id, &[value.clone()], &Ty::Bool) else { unreachable!() };
            let wrong = self.b.ins().bxor_imm_u(right, 1);
            self.fail_if(wrong, failure, &[value.clone()]);
            let (_, _, address) = self.parts(value);
            return Some(Val::Ref(address, ty.clone()));
        }
        let Val::Any(tag, _, address) = value else { unreachable!() };
        let wrong = self.b.ins().icmp_imm_s(IntCC::NotEqual, tag, tag_of(ty) as i64);
        self.fail_if(wrong, failure.clone(), &[value.clone()]);
        if slot_kind(ty) == SlotKind::Ref {
            let header_word = self.b.ins().load(ir::I64, MEMORY, address, field(0));
            let right = self.header_is(header_word, ty);
            let wrong = self.b.ins().bxor_imm_u(right, 1);
            self.fail_if(wrong, failure, &[value.clone()]);
        }
        Some(self.unpack(value, ty))
    }

    /// The interpreter's rule for conditions: nil, false and 0 are false.
    fn truthy(&mut self, value: Val) -> Ir {
        match value {
            Val::Nil => self.bool(false),
            Val::Bool(value) => value,
            Val::Int(value) => self.b.ins().icmp_imm_s(IntCC::NotEqual, value, 0),
            Val::Float(_) | Val::Ref(..) => self.bool(true),
            Val::Any(tag, bits, _) => {
                let float = self.b.ins().icmp_imm_s(IntCC::Equal, tag, FLOAT as i64);
                let object = self.b.ins().icmp_imm_s(IntCC::Equal, tag, REF as i64);
                let nonzero = self.b.ins().icmp_imm_s(IntCC::NotEqual, bits, 0);
                let always = self.b.ins().bor(float, object);
                self.b.ins().bor(always, nonzero)
            }
        }
    }

    // ---- Memory ----

    /// Take memory for a new object. All of it must be filled before the next call.
    fn alloc(&mut self, size: usize) -> Ir {
        let (next_at, end_at) = (
            offset_of!(Context, free) + offset_of!(Free, next),
            offset_of!(Context, free) + offset_of!(Free, end),
        );
        let next = self.load(ir::I64, next_at);
        let end = self.load(ir::I64, end_at);
        let after = self.b.ins().iadd_imm_s(next, size as i64);
        let full = self.b.ins().icmp(IntCC::UnsignedGreaterThan, after, end);
        let (out, on) = (self.b.create_block(), self.b.create_block());
        let object = self.b.append_block_param(on, ir::I64);
        self.b.set_cold_block(out);
        self.b.ins().brif(full, out, &[], on, &[BlockArg::Value(next)]);
        self.b.switch_to_block(out);
        let wanted = Val::Int(self.number(size as i64));
        self.help(Help::Collect, 0, &[wanted]);
        let next = self.load(ir::I64, next_at);
        self.b.ins().jump(on, &[BlockArg::Value(next)]);
        self.b.switch_to_block(on);
        let after = self.b.ins().iadd_imm_s(object, size as i64);
        self.store(after, next_at);
        self.b.declare_value_needs_stack_map(object);
        object
    }

    fn put(&mut self, object: Ir, offset: usize, word: u64) {
        let word = self.number(word as i64);
        self.b.ins().store(MEMORY, word, object, field(offset));
    }

    fn load_slot(&mut self, object: Ir, offset: usize, ty: &Ty) -> Val {
        let mut load = |ty, offset| self.b.ins().load(ty, MEMORY, object, field(offset));
        match ty {
            Ty::Nil => Val::Nil,
            Ty::Int => Val::Int(load(ir::I64, offset)),
            Ty::Float => Val::Float(load(ir::F64, offset)),
            Ty::Bool => Val::Bool(load(ir::I8, offset)),
            Ty::Any => {
                let (tag, payload) = (load(ir::I64, offset), load(ir::I64, offset + 8));
                self.split(tag, payload)
            }
            ty => {
                let address = load(ir::I64, offset);
                self.reference(address, ty)
            }
        }
    }

    /// `value` must be a `ty`, as `typed` gives it.
    fn store_slot(&mut self, object: Ir, offset: usize, value: Val) {
        let mut store = |value, offset| {
            self.b.ins().store(MEMORY, value, object, field(offset));
        };
        match value {
            Val::Int(value) | Val::Float(value) | Val::Ref(value, _) => store(value, offset),
            Val::Any(..) => {
                let (tag, payload) = self.pair(value);
                self.b.ins().store(MEMORY, tag, object, field(offset));
                self.b.ins().store(MEMORY, payload, object, field(offset + 8));
            }
            // The whole word, because a slot must not hold what was there before.
            Val::Nil | Val::Bool(_) => {
                let (_, bits, _) = self.parts(value);
                self.b.ins().store(MEMORY, bits, object, field(offset));
            }
        }
    }

    /// The length of an array or text, whose type is known.
    fn length(&mut self, object: Ir, ty: &Ty) -> Ir {
        self.check_object(object, ty);
        let offset = if is_shared_type(ty) { 16 } else { 8 };
        self.b.ins().load(ir::I64, MEMORY, object, field(offset))
    }

    /// The address of an item, from which its slot is `START` away. Ends the process if there is no
    /// such item.
    fn item(&mut self, array: Ir, ty: &Ty, index: Ir) -> Ir {
        let length = self.length(array, ty);
        let outside = self.b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, index, length);
        let function = self.name.clone();
        self.fail_if(outside, Failure::Outside { function }, &[Val::Int(index), Val::Int(length)]);
        self.item_address(array, ty, index)
    }

    fn item_address(&mut self, array: Ir, ty: &Ty, index: Ir) -> Ir {
        let shared = is_shared_type(ty);
        let items = self.b.ins().load(ir::I64, MEMORY, array, field(if shared { 8 } else { 16 }));
        let offset = self.b.ins().ishl_imm_s(index, if *ty == Ty::Array { 4 } else { 3 });
        self.b.ins().iadd(items, offset)
    }

    /// Make a function value.
    fn function(&mut self, index: usize, this: Val, captured: Val) -> Val {
        let function = self.alloc(FUNCTION_SIZE);
        self.put(function, 0, header(FUNCTION, 0));
        self.put(function, 8, index as u64);
        let this = self.to_any(this);
        self.store_slot(function, 16, this);
        self.store_slot(function, 32, captured);
        let ty = self.build.facts.bytecode.functions[index].types.as_ref().unwrap().value_type();
        if ty == Ty::Any { self.to_any(Val::Ref(function, ty)) } else { Val::Ref(function, ty) }
    }

    fn nothing_captured(&mut self) -> Val {
        let empty = self.build.runtime.empty.address();
        self.fixed(empty, Ty::Array)
    }

    /// `==`. Values of two kinds are never equal, not even 1 and 1.0.
    fn equal(&mut self, left: Val, right: Val) -> Ir {
        match (left, right) {
            (Val::Nil, Val::Nil) => self.bool(true),
            (Val::Int(l), Val::Int(r)) | (Val::Bool(l), Val::Bool(r)) => {
                self.b.ins().icmp(IntCC::Equal, l, r)
            }
            (Val::Float(l), Val::Float(r)) => self.b.ins().fcmp(FloatCC::Equal, l, r),
            // Objects and functions are equal only to themselves.
            (Val::Ref(l, Ty::Named(_) | Ty::Fn(_)), Val::Ref(r, _)) => self.b.ins().icmp(IntCC::Equal, l, r),
            (Val::Ref(_, l), Val::Ref(_, r)) if l != r => self.bool(false),
            (left @ (Val::Any(..) | Val::Ref(..)), right @ (Val::Any(..) | Val::Ref(..))) => {
                match self.ask(Help::Equal, 0, &[left, right], &Ty::Bool) {
                    Val::Bool(equal) => equal,
                    _ => unreachable!(),
                }
            }
            // One side is a plain value, so an object is never equal to it.
            (any @ Val::Any(..), plain) | (plain, any @ Val::Any(..)) => {
                let Val::Any(tag, bits, _) = any else { unreachable!() };
                let same = match plain {
                    Val::Float(value) => {
                        let float = self.b.ins().bitcast(ir::F64, MemFlagsData::new(), bits);
                        self.b.ins().fcmp(FloatCC::Equal, float, value)
                    }
                    _ => {
                        let (_, value, _) = self.parts(plain.clone());
                        self.b.ins().icmp(IntCC::Equal, bits, value)
                    }
                };
                let (want, _, _) = self.parts(plain);
                let same_tag = self.b.ins().icmp(IntCC::Equal, tag, want);
                self.b.ins().band(same_tag, same)
            }
            _ => self.bool(false),
        }
    }
}

/// Where a register lives.
#[derive(Clone, Copy)]
enum Reg {
    /// Never read, so writes to it are dropped.
    Unread,
    Nil,
    One(Variable),
    Any(Variable, Variable, Variable),
}

/// Writes the code for the bytecode of one function.
pub(super) struct Translator<'a, 'b> {
    e: Emitter<'a, 'b>,
    plan: &'a Plan<'b>,
    registers: Vec<Reg>,
    params: Vec<Val>,
    this: Val,
    captured: Val,
    /// The block of each instruction that a jump lands on.
    blocks: HashMap<usize, Block>,
}

impl<'a, 'b> Deref for Translator<'a, 'b> {
    type Target = Emitter<'a, 'b>;

    fn deref(&self) -> &Self::Target {
        &self.e
    }
}

impl DerefMut for Translator<'_, '_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.e
    }
}

impl<'a, 'b> Translator<'a, 'b> {
    pub fn new(mut e: Emitter<'a, 'b>, plan: &'a Plan<'b>) -> Self {
        let this = if plan.uses_this { e.parameter(&plan.types.this) } else { Val::Nil };
        let captured = if plan.captures() { e.parameter(&Ty::Array) } else { Val::Nil };
        let params = plan.types.params.iter().map(|ty| e.parameter(ty)).collect();
        let address = |e: &mut Emitter| {
            let variable = e.b.declare_var(ir::I64);
            e.b.declare_var_needs_stack_map(variable);
            variable
        };
        let registers = plan
            .registers
            .iter()
            .enumerate()
            .map(|(register, ty)| match (ty, slot_kind(ty)) {
                _ if !plan.read.contains(&register) => Reg::Unread,
                (Ty::Nil, _) => Reg::Nil,
                (Ty::Any, _) => Reg::Any(e.b.declare_var(ir::I64), e.b.declare_var(ir::I64), address(&mut e)),
                (_, SlotKind::Ref) => Reg::One(address(&mut e)),
                _ => Reg::One(e.b.declare_var(machine_types(ty)[0])),
            })
            .collect();
        Translator { e, plan, registers, params, this, captured, blocks: HashMap::new() }
    }

    pub fn translate(mut self) -> Result<(), Unsupported> {
        self.pay_and_check_stack();
        let zero = self.number(0);
        for register in self.registers.clone() {
            if let Reg::Any(tag, bits, address) = register {
                for variable in [tag, bits, address] {
                    self.b.def_var(variable, zero);
                }
            }
        }

        let code = &self.plan.function.instructions;
        let mut landings = HashSet::from([0]);
        for (pc, step) in self.plan.steps.iter().enumerate() {
            for jump in &step.jumps {
                landings.insert(target(pc, jump.offset, code.len()).ok_or("a jump leaves the function")?);
            }
        }
        for pc in landings {
            let block = self.b.create_block();
            self.blocks.insert(pc, block);
        }
        let start = self.blocks[&0];
        self.b.ins().jump(start, &[]);

        // Is there code that leads to the instruction at hand?
        let mut open = false;
        for (pc, inst) in code.iter().enumerate() {
            if let Some(block) = self.blocks.get(&pc).copied() {
                if open {
                    self.b.ins().jump(block, &[]);
                }
                self.b.switch_to_block(block);
                open = true;
            }
            if open {
                open = self.instruction(pc, inst).map_err(|reason| {
                    format!("{} at instruction {}", reason, pc)
                })?;
            }
        }
        if open {
            return Err("runs off its end".to_string());
        }
        self.e.finish();
        Ok(())
    }

    // ---- Operands ----

    fn register(&mut self, register: usize) -> Val {
        match self.registers[register] {
            Reg::Nil | Reg::Unread => Val::Nil,
            Reg::Any(tag, bits, address) => {
                Val::Any(self.b.use_var(tag), self.b.use_var(bits), self.b.use_var(address))
            }
            Reg::One(variable) => {
                let value = self.b.use_var(variable);
                match &self.plan.registers[register] {
                    Ty::Int => Val::Int(value),
                    Ty::Float => Val::Float(value),
                    Ty::Bool => Val::Bool(value),
                    ty => Val::Ref(value, ty.clone()),
                }
            }
        }
    }

    fn value(&mut self, operand: &OperandType) -> Result<Val, Unsupported> {
        Ok(match operand {
            OperandType::Register(register) => self.register(*register),
            OperandType::Argument(index) => self.params[*index].clone(),
            OperandType::This => self.this.clone(),
            OperandType::Captured(index) => self.captured(*index)?,
            OperandType::SelfProc => Val::Int(self.load(ir::I64, offset_of!(Context, pid))),
            OperandType::Function(name) => {
                let index = self.build.facts.indices[name.as_str()];
                let captured = self.nothing_captured();
                self.function(index, Val::Nil, captured)
            }
            OperandType::Constant(value) => self.constant(value)?,
            _ => return Err("uses an operand without a native form".to_string()),
        })
    }

    fn constant(&mut self, value: &Value) -> Result<Val, Unsupported> {
        Ok(match value {
            Value::Nil => Val::Nil,
            Value::Int(n) => Val::Int(self.number(*n)),
            Value::Float(n) => Val::Float(self.b.ins().f64const(*n)),
            Value::Bool(n) => Val::Bool(self.bool(*n)),
            Value::String(text) => {
                let address = self.build.text(text);
                self.fixed(address, Ty::Text)
            }
            value => {
                let ty = crate::bytecode::verify::constant_type(value)?;
                let id = self.build.constant(value)?;
                self.ask(Help::Constant, id, &[], &ty)
            }
        })
    }

    /// Branch on whether the closure captured this many values. Gives the address of its items, the
    /// block to go on in if it did, and the block for if it didn't.
    fn find_captured(&mut self, index: usize) -> Result<(Ir, Block), Unsupported> {
        let Val::Ref(captured, _) = self.captured.clone() else {
            return Err("uses a captured value but isn't a closure".to_string());
        };
        let length = self.length(captured, &Ty::Array);
        let missing = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThanOrEqual, length, index as i64);
        let (out, on) = self.branch_cold(missing);
        self.b.switch_to_block(on);
        let items = self.b.ins().load(ir::I64, MEMORY, captured, field(16));
        Ok((items, out))
    }

    fn captured(&mut self, index: usize) -> Result<Val, Unsupported> {
        let (items, missing) = self.find_captured(index)?;
        let done = self.b.create_block();
        let (tag, payload) = (self.b.append_block_param(done, ir::I64), self.b.append_block_param(done, ir::I64));
        let at = START + 16 * index;
        let have = [at, at + 8].map(|at| BlockArg::Value(self.b.ins().load(ir::I64, MEMORY, items, field(at))));
        self.b.ins().jump(done, &have);
        self.b.switch_to_block(missing);
        let zero = BlockArg::Value(self.number(0));
        self.b.ins().jump(done, &[zero, zero]);
        self.b.switch_to_block(done);
        Ok(self.split(tag, payload))
    }

    fn write(&mut self, operand: &OperandType, value: Val) -> Result<(), Unsupported> {
        match operand {
            OperandType::Register(register) => self.write_register(*register, value),
            OperandType::Captured(index) => {
                let value = self.to_any(value);
                let (items, missing) = self.find_captured(*index)?;
                self.store_slot(items, START + 16 * index, value);
                self.b.ins().jump(missing, &[]);
                self.b.switch_to_block(missing);
                Ok(())
            }
            _ => Err("writes outside its registers".to_string()),
        }
    }

    fn write_register(&mut self, register: usize, value: Val) -> Result<(), Unsupported> {
        let to = self.registers[register];
        if let Reg::Unread = to {
            return Ok(());
        }
        let plan = self.plan;
        match (to, self.typed(value, &plan.registers[register])?) {
            (Reg::Any(tag, bits, address), Val::Any(new_tag, new_bits, new_address)) => {
                self.b.def_var(tag, new_tag);
                self.b.def_var(bits, new_bits);
                self.b.def_var(address, new_address);
            }
            (Reg::One(to), Val::Int(value) | Val::Float(value) | Val::Bool(value) | Val::Ref(value, _)) => {
                self.b.def_var(to, value);
            }
            _ => {}
        }
        Ok(())
    }

    // ---- Instructions ----

    /// Returns whether control can go on to the next instruction.
    fn instruction(&mut self, pc: usize, inst: &Instruction) -> Result<bool, Unsupported> {
        use Opcode::*;
        let ops = inst.operands.as_slice();
        // vrka loads a function into a register before it calls the function by name.
        if let (LoadConst | GetProp, Some(OperandType::Register(to))) = (inst.opcode, ops.last()) {
            if !self.plan.read.contains(to) {
                return Ok(true);
            }
        }
        match inst.opcode {
            Nop => {}
            Trap => {
                let message = match &ops[0] {
                    OperandType::Constant(Value::String(message)) => message.clone(),
                    _ => "trap".to_string(),
                };
                self.fail(Failure::Trap(message), &[]);
                return Ok(false);
            }
            LoadConst => {
                let value = self.value(&ops[0])?;
                self.write(&ops[1], value)?;
            }
            Cast => {
                let value = self.value(&ops[0])?;
                let OperandType::Type(ty) = &ops[1] else {
                    return Err("has a cast without a type".to_string());
                };
                let failure = Failure::Cast {
                    function: self.name.clone(),
                    expected: self.build.facts.bytecode.type_name(ty),
                };
                match self.cast(value, ty, failure) {
                    Some(value) => self.write(&ops[2], value)?,
                    None => return Ok(false),
                }
            }
            Jump => {
                let to = self.jump_target(pc, &ops[0])?;
                self.b.ins().jump(to, &[]);
                return Ok(false);
            }
            JumpTrue | JumpFalse => {
                let value = self.value(&ops[0])?;
                let condition = self.truthy(value);
                let next = self.b.create_block();
                // The way to a backward target goes through a block that pays first.
                let taken = self.b.create_block();
                if inst.opcode == JumpTrue {
                    self.b.ins().brif(condition, taken, &[], next, &[]);
                } else {
                    self.b.ins().brif(condition, next, &[], taken, &[]);
                }
                self.b.switch_to_block(taken);
                let to = self.jump_target(pc, &ops[1])?;
                self.b.ins().jump(to, &[]);
                self.b.switch_to_block(next);
            }
            Match => {
                self.match_value(pc, ops)?;
                return Ok(false);
            }
            Ret => {
                let value = match ops.first() {
                    Some(operand) => self.value(operand)?,
                    None => Val::Nil,
                };
                let plan = self.plan;
                let value = self.typed(value, &plan.types.ret)?;
                let mut values = Vec::new();
                self.spread(value, &mut values);
                self.b.ins().return_(&values);
                return Ok(false);
            }
            Call => {
                let args = ops[2..ops.len() - 1].iter().map(|arg| self.value(arg)).collect::<Result<_, _>>()?;
                match self.call(&ops[0], args)? {
                    Some(result) => self.write(&ops[ops.len() - 1], result)?,
                    None => return Ok(false),
                }
            }
            Send => {
                let (pid, message) = (self.value(&ops[0])?, self.value(&ops[1])?);
                self.help(Help::Send, 0, &[pid, message]);
            }
            Receive => {
                let message = self.ask(Help::Receive, 0, &[], &Ty::Any);
                self.write(&ops[0], message)?;
            }
            RecvStart | RecvNext | RecvTake => {
                let op = match inst.opcode {
                    RecvStart => MailboxOp::Start,
                    RecvNext => MailboxOp::Next,
                    _ => MailboxOp::Take,
                };
                self.help(Help::Mailbox, op as u32, &[]);
            }
            RecvHas => {
                let has = self.ask(Help::Mailbox, MailboxOp::Has as u32, &[], &Ty::Bool);
                self.write(&ops[0], has)?;
            }
            RecvPeek => {
                let message = self.ask(Help::Mailbox, MailboxOp::Peek as u32, &[], &Ty::Any);
                self.write(&ops[0], message)?;
            }
            RecvWait => {
                let after = self.value(&ops[0])?;
                let timed_out = self.ask(Help::Mailbox, MailboxOp::Wait as u32, &[after], &Ty::Bool);
                self.write(&ops[1], timed_out)?;
            }
            Spawn => {
                let mut args = Vec::new();
                let function = match &ops[0] {
                    OperandType::Function(name) => self.build.facts.indices[name.as_str()] as u32,
                    callee => {
                        args.push(self.value(callee)?);
                        u32::MAX
                    }
                };
                for arg in &ops[2..ops.len() - 1] {
                    args.push(self.value(arg)?);
                }
                let pid = self.ask(Help::Spawn, function, &args, &Ty::Int);
                self.write(&ops[ops.len() - 1], pid)?;
            }
            Add | Sub | Mul | Div | Rem => {
                let (left, right) = (self.value(&ops[0])?, self.value(&ops[1])?);
                let result = self.arithmetic(inst.opcode, left, right);
                self.write(&ops[2], result)?;
            }
            Eq | Neq | Lt | Le | Gt | Ge => {
                let (left, right) = (self.value(&ops[0])?, self.value(&ops[1])?);
                let result = self.compare(inst.opcode, left, right);
                self.write(&ops[2], Val::Bool(result))?;
            }
            And | Or => {
                let (left, right) = (self.value(&ops[0])?, self.value(&ops[1])?);
                let result = match (left, right) {
                    (Val::Bool(l), Val::Bool(r)) => Val::Bool(self.and_or(inst.opcode, l, r)),
                    (Val::Int(l), Val::Int(r)) => Val::Int(self.and_or(inst.opcode, l, r)),
                    (left, right) => self.binary(inst.opcode, left, right),
                };
                self.write(&ops[2], result)?;
            }
            Not => {
                let result = match self.value(&ops[0])? {
                    Val::Bool(value) => Val::Bool(self.b.ins().bxor_imm_u(value, 1)),
                    Val::Int(value) => Val::Int(self.b.ins().bnot(value)),
                    value @ Val::Any(..) => self.ask(Help::Not, 0, &[value], &Ty::Any),
                    _ => Val::Nil,
                };
                self.write(&ops[1], result)?;
            }
            SConcatRRR | BuildString => {
                let parts = ops[..ops.len() - 1].iter().map(|part| self.value(part)).collect::<Result<_, _>>()?;
                let text = self.join(parts);
                self.write(&ops[ops.len() - 1], text)?;
            }
            FormatValue => {
                let args: Vec<Val> =
                    ops[..ops.len() - 1].iter().map(|part| self.value(part)).collect::<Result<_, _>>()?;
                let text = self.ask(Help::Format, 0, &args, &Ty::Text);
                self.write(&ops[ops.len() - 1], text)?;
            }
            MakeEnv => {
                let OperandType::RegisterList(items) = &ops[1] else {
                    return Err("has a bad list of values".to_string());
                };
                let array = self.new_array(items);
                self.write(&ops[0], array)?;
            }
            MakeClosure => {
                let OperandType::Function(name) = &ops[0] else {
                    return Err("makes a closure from a value".to_string());
                };
                let index = self.build.facts.indices[name.as_str()];
                let captured = self.value(&ops[1])?;
                let closure = self.function(index, Val::Nil, captured);
                self.write(&ops[2], closure)?;
            }
            NewObject => {
                let record = self.ask(Help::NewRecord, 0, &[], &Ty::Any);
                self.write(&ops[0], record)?;
            }
            NewStruct => {
                let (OperandType::Property(name), OperandType::RegisterList(fields)) = (&ops[0], &ops[1]) else {
                    return Err("has a bad list of fields".to_string());
                };
                let layout = self.layout(name)?;
                let shape = self.build.runtime.shapes.of_layout(layout).start;
                let object = self.new_object(shape, fields, layout)?;
                self.write(&ops[2], object)?;
            }
            EMakeEnum => {
                let (
                    OperandType::Constant(Value::String(name)),
                    OperandType::Constant(Value::String(variant)),
                    OperandType::RegisterList(payload),
                ) = (&ops[0], &ops[1], &ops[2])
                else {
                    return Err("has a bad list of values".to_string());
                };
                let layout = self.layout(name)?;
                let shape = self.build.runtime.shapes.of_variant(layout, variant).ok_or("uses an unknown variant")?;
                let object = self.new_object(shape, payload, layout)?;
                self.write(&ops[3], object)?;
            }
            GetProp => {
                let value = self.get_property(&ops[0], &ops[1], &ops[2])?;
                self.write(&ops[2], value)?;
            }
            SetProp => {
                let OperandType::Property(name) = &ops[1] else {
                    return Err("has a bad property access".to_string());
                };
                let (object, value) = (self.value(&ops[0])?, self.value(&ops[2])?);
                self.set_property(object, name, value)?;
            }
            GetIndex | IArrayGet | FArrayGet => {
                let (array, index) = (self.value(&ops[0])?, self.value(&ops[1])?);
                let item = self.get_item(array, index);
                self.write(&ops[2], item)?;
            }
            ArraySet | IArraySet | FArraySet => {
                let (array, index) = (self.value(&ops[0])?, self.value(&ops[1])?);
                let item = self.value(&ops[2])?;
                self.set_item(array, index, item);
            }
            ArrayLen => {
                let length = match self.value(&ops[0])? {
                    Val::Ref(object, ty) if kind_of(&ty).is_some() => Val::Int(self.length(object, &ty)),
                    value => self.ask(Help::Length, 0, &[value], &Ty::Int),
                };
                self.write(&ops[1], length)?;
            }
            NewIntArray | NewFloatArray => {
                let length = self.value(&ops[0])?;
                let (kind, ty) = match inst.opcode {
                    NewIntArray => (INT_ARRAY, Ty::IntArray),
                    _ => (FLOAT_ARRAY, Ty::FloatArray),
                };
                let array = self.ask(Help::NewArray, kind as u32, &[length], &ty);
                self.write(&ops[1], array)?;
            }
            Share => {
                let array = self.value(&ops[0])?;
                let (extra, ty) = match &ops[1] {
                    OperandType::Type(Ty::Int) => (0, Ty::SharedInts),
                    OperandType::Type(Ty::Float) => (1, Ty::SharedFloats),
                    OperandType::Type(Ty::Bool) => (2, Ty::SharedBools),
                    // A struct: the checker found which.
                    _ => match &ops[2] {
                        OperandType::Register(to) => match self.plan.registers.get(*to) {
                            Some(ty @ Ty::SharedStruct(_)) => (3, ty.clone()),
                            _ => (3, Ty::Any),
                        },
                        _ => (3, Ty::Any),
                    },
                };
                let shared = self.ask(Help::Share, extra, &[array], &ty);
                self.write(&ops[2], shared)?;
            }
            fast => {
                let Some(general) = general_form(fast) else {
                    return Err(format!("uses '{}'", fast.as_str()));
                };
                let (left, right) = (self.value(&ops[0])?, self.value(&ops[1])?);
                let result = match general {
                    Eq | Lt | Gt => Val::Bool(self.compare(general, left, right)),
                    _ => self.arithmetic(general, left, right),
                };
                self.write(&ops[2], result)?;
            }
        }
        Ok(true)
    }

    fn layout(&self, name: &str) -> Result<u32, Unsupported> {
        let layout = self.build.facts.program.layout(name);
        layout.map(|layout| layout.id).ok_or_else(|| "uses an unknown type".to_string())
    }

    fn and_or(&mut self, opcode: Opcode, left: Ir, right: Ir) -> Ir {
        if opcode == Opcode::And { self.b.ins().band(left, right) } else { self.b.ins().bor(left, right) }
    }

    /// The block to jump to. Pays for the jump if it goes back.
    fn jump_target(&mut self, pc: usize, operand: &OperandType) -> Result<Block, Unsupported> {
        let OperandType::Offset(offset) = operand else {
            return Err("has a jump without an offset".to_string());
        };
        if *offset <= 0 {
            self.pay();
        }
        let to = target(pc, *offset, self.plan.function.instructions.len());
        to.and_then(|to| self.blocks.get(&to).copied()).ok_or_else(|| "has a bad jump".to_string())
    }

    // ---- Calls ----

    /// `None` if the call always fails.
    fn call(&mut self, callee: &OperandType, args: Vec<Val>) -> Result<Option<Val>, Unsupported> {
        let facts = self.build.facts;
        if let OperandType::Function(name) = callee {
            let index = facts.indices[name.as_str()];
            let Some(types) = &facts.bytecode.functions[index].types else {
                return self.builtin(name, args).map(Some);
            };
            if !self.build.plans.contains_key(&index) {
                // It stays interpreted: the VM runs it, and native code waits for the result.
                let mut given = Vec::with_capacity(args.len());
                for (arg, ty) in args.into_iter().zip(&types.params) {
                    given.push(self.typed(arg, ty)?);
                }
                return Ok(Some(self.ask(Help::Call, index as u32, &given, &types.ret)));
            }
            let mut given = self.hidden(index, Val::Nil)?;
            for (arg, ty) in args.into_iter().zip(&types.params) {
                given.push(self.typed(arg, ty)?);
            }
            return Ok(Some(self.call_native(index, given, &types.ret)));
        }
        let method = match callee {
            OperandType::Register(register) => self.plan.methods.get(register).cloned(),
            _ => None,
        };
        let owner = self.value(callee)?;
        self.call_method(method, owner, args)
    }

    /// Call a method of `owner`, or `owner` itself if there is no method.
    fn call_method(&mut self, method: Option<Method>, owner: Val, args: Vec<Val>) -> Result<Option<Val>, Unsupported> {
        let facts = self.build.facts;
        match method {
            None => self.call_value(owner, args).map(Some),
            Some(Method::Dynamic(name)) => self.call_dynamic(&name, owner, args).map(Some),
            Some(Method::Builtin(name)) => {
                let args = std::iter::once(owner).chain(args).collect();
                self.builtin(&name, args).map(Some)
            }
            Some(Method::Function(index) | Method::Static(index)) => {
                let function = &facts.bytecode.functions[index];
                let types = function.types.as_ref().ok_or("calls a method without types")?;
                if args.len() != types.params.len() {
                    let message = format!(
                        "'{}' takes {} argument(s), got {}",
                        function.name,
                        types.params.len(),
                        args.len()
                    );
                    self.fail(Failure::Trap(message), &[]);
                    return Ok(None);
                }
                if self.typed(owner.clone(), &types.this).is_err() {
                    self.fail(Failure::MissingObject { function: function.name.clone() }, &[]);
                    return Ok(None);
                }
                if matches!(method, Some(Method::Static(_))) && self.build.plans[&index].uses_this {
                    return Err("calls a method on a type".to_string());
                }
                let mut given = self.hidden(index, owner)?;
                let Some(args) = self.check_arguments(args, types, &function.name)? else { return Ok(None) };
                given.extend(args);
                Ok(Some(self.call_native(index, given, &types.ret)))
            }
        }
    }

    /// Call the method `name` of a value whose type is only known while the program runs: one branch
    /// for each type that has such a method, each the same as a call where the type is known. A value
    /// of another type is called like the interpreter would: through its field of that name.
    fn call_dynamic(&mut self, name: &str, owner: Val, args: Vec<Val>) -> Result<Val, Unsupported> {
        let owner = self.to_any(owner);
        let Val::Any(tag, bits, address) = owner.clone() else { unreachable!("to_any gives an any") };
        let done = self.b.create_block();
        for ty in [ir::I64, ir::I64, ir::I64] {
            self.b.append_block_param(done, ty);
        }
        let leave = |this: &mut Self, result: Val| {
            let (tag, bits, address) = this.parts(result);
            this.b.ins().jump(done, &[tag.into(), bits.into(), address.into()]);
        };
        for (ty, method) in self.build.facts.candidates(name) {
            let other = self.b.create_block();
            if slot_kind(&ty) == SlotKind::Word {
                let same = self.b.ins().icmp_imm_s(IntCC::Equal, tag, tag_of(&ty) as i64);
                self.go_on_if(same, other);
            } else {
                let is_ref = self.b.ins().icmp_imm_s(IntCC::Equal, tag, REF as i64);
                self.go_on_if(is_ref, other);
                let header_word = self.b.ins().load(ir::I64, MEMORY, address, field(0));
                let same = self.header_is(header_word, &ty);
                self.go_on_if(same, other);
            }
            let typed = self.unpack(owner.clone(), &ty);
            if let Some(result) = self.call_method(Some(method), typed, args.clone())? {
                leave(self, result);
            }
            self.b.switch_to_block(other);
        }
        let _ = bits;
        let field = self.build.name(name);
        let callee = self.ask(Help::Field, field, &[owner], &Ty::Any);
        let result = self.call_value(callee, args)?;
        leave(self, result);
        self.b.switch_to_block(done);
        let params = self.b.block_params(done).to_vec();
        self.b.declare_value_needs_stack_map(params[2]);
        Ok(Val::Any(params[0], params[1], params[2]))
    }

    /// The arguments of a native function that come before the ones in its signature.
    fn hidden(&mut self, index: usize, this: Val) -> Result<Vec<Val>, Unsupported> {
        let plan = &self.build.plans[&index];
        let (uses_this, captures, ty) = (plan.uses_this, plan.captures(), plan.types.this.clone());
        let mut hidden = Vec::new();
        if uses_this {
            hidden.push(self.typed(this, &ty)?);
        }
        if captures {
            hidden.push(self.nothing_captured());
        }
        Ok(hidden)
    }

    /// Call whatever function the value is.
    fn call_value(&mut self, callee: Val, args: Vec<Val>) -> Result<Val, Unsupported> {
        let bad = self.b.create_block();
        self.b.set_cold_block(bad);
        let refuse_if = |this: &mut Self, condition: Ir| {
            let next = this.b.create_block();
            this.b.ins().brif(condition, bad, &[], next, &[]);
            this.b.switch_to_block(next);
        };
        let (tag, _, function) = self.parts(callee.clone());
        let plain = self.b.ins().icmp_imm_s(IntCC::NotEqual, tag, REF as i64);
        refuse_if(self, plain);
        let header_word = self.b.ins().load(ir::I64, MEMORY, function, field(0));
        let other = self.b.ins().icmp_imm_s(IntCC::NotEqual, header_word, header(FUNCTION, 0) as i64);
        refuse_if(self, other);
        let index = self.b.ins().load(ir::I64, MEMORY, function, field(8));
        let offset = self.b.ins().imul_imm_s(index, size_of::<Callable>() as i64);
        let table = self.build.callables as i64;
        let entry = self.b.ins().iadd_imm_s(offset, table);
        let params = self.b.ins().load(ir::I64, MEMORY, entry, field(offset_of!(Callable, params)));
        let wrong_count = self.b.ins().icmp_imm_s(IntCC::NotEqual, params, args.len() as i64);
        refuse_if(self, wrong_count);

        // Fill the refusal block now, so that every block is finished before the next one starts.
        let go = self.b.create_block();
        self.b.ins().jump(go, &[]);
        self.b.switch_to_block(bad);
        self.help(Help::BadCall, args.len() as u32, &[callee.clone()]);
        self.never();
        self.b.switch_to_block(go);

        let code = self.b.ins().load(ir::I64, MEMORY, entry, field(offset_of!(Callable, code)));
        let sig = callable_signature(self.module, args.len());
        let sig = self.b.import_signature(sig);
        let mut given = vec![self.context, function];
        for arg in args {
            let (tag, payload) = self.pair(arg);
            given.extend([tag, payload]);
        }
        let call = self.b.ins().call_indirect(sig, code, &given);
        let mut results = self.b.inst_results(call).to_vec().into_iter();
        let result = self.receive(&mut results, &Ty::Any);
        // Calls through a typed register promise the type of the result, and the callee keeps it.
        let result = match &callee {
            Val::Ref(_, Ty::Fn(sig)) => self.unpack(result, &sig.ret),
            _ => result,
        };
        Ok(result)
    }

    fn builtin(&mut self, name: &str, args: Vec<Val>) -> Result<Val, Unsupported> {
        let option = |this: &Self| this.build.option.ok_or("needs an Option type that the program doesn't have");
        Ok(match (name, args.as_slice()) {
            ("push", [array, item]) => self.push(array.clone(), item.clone()),
            ("pop", _) => {
                let option = option(self)?;
                self.ask(Help::Pop, option, &args, &Ty::Any)
            }
            ("get", _) => {
                let result = self.build.result.ok_or("needs a Result type that the program doesn't have")?;
                self.ask(Help::Get, result, &args, &Ty::Any)
            }
            ("shared_add", [Val::Ref(array, Ty::SharedInts), Val::Int(index), Val::Int(n)]) => {
                let (index, n) = (*index, *n);
                let at = self.item(*array, &Ty::SharedInts, index);
                Val::Int(self.b.ins().atomic_rmw(ir::I64, MEMORY, AtomicRmwOp::Add, at, n))
            }
            ("shared_add", _) => self.ask(Help::SharedAdd, 0, &args, &Ty::Any),
            ("shared_swap_if", [Val::Ref(array, Ty::SharedInts), Val::Int(index), Val::Int(want), Val::Int(new)]) => {
                let (want, new) = (*want, *new);
                let at = self.item(*array, &Ty::SharedInts, *index);
                let old = self.b.ins().atomic_cas(MEMORY, at, want, new);
                Val::Bool(self.b.ins().icmp(IntCC::Equal, old, want))
            }
            ("shared_swap_if", _) => self.ask(Help::SwapIf, 0, &args, &Ty::Any),
            ("len", [Val::Ref(object, ty)]) if kind_of(ty).is_some() => Val::Int(self.length(*object, ty)),
            _ if super::plan::SYNC_BUILTINS.contains(&name) => {
                let name = self.build.name(name);
                self.ask(Help::Sync, name, &args, &Ty::Any)
            }
            _ => {
                let name = self.build.name(name);
                self.ask(Help::Builtin, name, &args, &Ty::Any)
            }
        })
    }

    // ---- Texts, arrays and objects ----

    fn join(&mut self, mut parts: Vec<Val>) -> Val {
        loop {
            let rest = parts.split_off(parts.len().min(ARGS));
            let text = self.ask(Help::Text, 0, &parts, &Ty::Text);
            if rest.is_empty() {
                return text;
            }
            parts = vec![text];
            parts.extend(rest);
        }
    }

    /// A general array that holds these registers.
    fn new_array(&mut self, items: &[usize]) -> Val {
        let array = self.alloc(ARRAY_SIZE + START + 16 * items.len());
        self.put(array, 0, header(ARRAY, 0));
        self.put(array, 8, items.len() as u64);
        let slots = self.b.ins().iadd_imm_s(array, ARRAY_SIZE as i64);
        self.b.ins().store(MEMORY, slots, array, field(16));
        self.put(array, ARRAY_SIZE, header(ITEMS, 0));
        self.put(array, ARRAY_SIZE + 8, items.len() as u64);
        for (i, register) in items.iter().enumerate() {
            let item = self.register(*register);
            let item = self.to_any(item);
            self.store_slot(array, ARRAY_SIZE + START + 16 * i, item);
        }
        Val::Ref(array, Ty::Array)
    }

    fn new_object(&mut self, shape: usize, registers: &[usize], layout: u32) -> Result<Val, Unsupported> {
        let shape_of = &self.build.runtime.shapes.shapes[shape];
        let (size, slots) = (shape_of.size, shape_of.slots.clone());
        let object = self.alloc(size);
        self.put(object, 0, header(OBJECT, shape as u32));
        for (slot, register) in slots.iter().zip(registers) {
            let value = self.register(*register);
            let value = self.typed(value, &slot.ty)?;
            self.store_slot(object, slot.offset, value);
        }
        Ok(Val::Ref(object, Ty::Named(layout)))
    }

    /// The slot of a struct's field.
    fn slot(&self, layout: u32, name: &str) -> Option<Slot> {
        let shapes = &self.build.runtime.shapes;
        shapes.shapes[shapes.of_layout(layout).start].field(name).cloned()
    }

    fn get_property(&mut self, object: &OperandType, name: &OperandType, to: &OperandType) -> Result<Val, Unsupported> {
        let (OperandType::Property(name), OperandType::Register(to)) = (name, to) else {
            return Err("has a bad property access".to_string());
        };
        if let Some(Method::Static(_)) = self.plan.methods.get(to) {
            return Ok(Val::Nil);
        }
        let value = self.value(object)?;
        if self.plan.methods.contains_key(to) {
            // The call looks the method up again, and only needs the object.
            return Ok(value);
        }
        match &value {
            Val::Ref(object, Ty::Named(layout)) => {
                if let Some(slot) = self.slot(*layout, name) {
                    self.check_object(*object, &Ty::Named(*layout));
                    return Ok(self.load_slot(*object, slot.offset, &slot.ty));
                }
            }
            Val::Ref(object, ty @ Ty::SharedStruct(layout)) => {
                if let Some((at, field)) = self.shared_field(*object, ty, *layout, name) {
                    let bits = self.b.ins().atomic_load(ir::I64, MEMORY, at);
                    return Ok(match field {
                        Ty::Float => Val::Float(self.b.ins().bitcast(ir::F64, MemFlagsData::new(), bits)),
                        Ty::Bool => Val::Bool(self.b.ins().icmp_imm_s(IntCC::NotEqual, bits, 0)),
                        _ => Val::Int(bits),
                    });
                }
                // A struct inside: the VM makes a view of the same block.
                let inner = self.build.runtime.shared_shapes.get(*layout as usize).and_then(|shape| {
                    match &shape.as_ref()?.field(name)?.kind {
                        crate::lang::shared::FieldKind::Struct(inner) => Some(inner.layout.id),
                        _ => None,
                    }
                });
                if let Some(inner) = inner {
                    let name = self.build.name(name);
                    return Ok(self.ask(Help::Field, name, &[value.clone()], &Ty::SharedStruct(inner)));
                }
            }
            Val::Ref(object, ty) if name == "length" && kind_of(ty).is_some() => {
                return Ok(Val::Int(self.length(*object, ty)));
            }
            _ => {}
        }
        // `plan` has made sure that a method can be a value here.
        let facts = self.build.facts;
        if let Some(index) = facts.method_index(&value_type(&value), name) {
            let captured = self.nothing_captured();
            return Ok(self.function(index, value, captured));
        }
        let name = self.build.name(name);
        Ok(self.ask(Help::Field, name, &[value], &Ty::Any))
    }

    /// The address of a shared struct's field, and its type.
    /// Only for a number or bool field; the VM makes the view of a struct inside.
    fn shared_field(&mut self, object: Ir, ty: &Ty, layout: u32, name: &str) -> Option<(Ir, Ty)> {
        let shape = self.build.runtime.shared_shapes.get(layout as usize)?.as_ref()?;
        let found = shape.field(name)?;
        let crate::lang::shared::FieldKind::Word(item) = &found.kind else { return None };
        let (place, item) = (found.at, item.clone());
        self.check_object(object, ty);
        let block = self.b.ins().load(ir::I64, MEMORY, object, field(8));
        let first = self.b.ins().load(ir::I64, MEMORY, object, field(24));
        let word = self.b.ins().iadd_imm_s(first, place as i64);
        let offset = self.b.ins().ishl_imm_s(word, 3);
        Some((self.b.ins().iadd(block, offset), item))
    }

    fn set_property(&mut self, object: Val, name: &str, value: Val) -> Result<(), Unsupported> {
        if let Val::Ref(object, ty @ Ty::SharedStruct(layout)) = &object {
            let (object, ty, layout) = (*object, ty.clone(), *layout);
            if let Some((at, field)) = self.shared_field(object, &ty, layout, name) {
                let value = self.typed(value, &field)?;
                let (_, bits, _) = self.parts(value);
                self.b.ins().atomic_store(MEMORY, bits, at);
                return Ok(());
            }
        }
        if let Val::Ref(object, Ty::Named(layout)) = &object {
            if let Some(slot) = self.slot(*layout, name) {
                let value = self.typed(value, &slot.ty)?;
                self.check_object(*object, &Ty::Named(*layout));
                self.store_slot(*object, slot.offset, value);
                return Ok(());
            }
        }
        let name = self.build.name(name);
        self.help(Help::SetField, name, &[object, value]);
        Ok(())
    }

    fn get_item(&mut self, array: Val, index: Val) -> Val {
        let item = match (&array, &index) {
            (Val::Ref(array, ty), Val::Int(index)) => item_type(ty).map(|item| (*array, ty.clone(), *index, item)),
            _ => None,
        };
        let Some((address, ty, index, item)) = item else {
            let ty = match &array {
                Val::Ref(_, ty) => item_type(ty).unwrap_or(Ty::Any),
                _ => Ty::Any,
            };
            return self.ask(Help::Index, 0, &[array, index], &ty);
        };
        let at = self.item(address, &ty, index);
        match ty {
            Ty::SharedInts => Val::Int(self.b.ins().atomic_load(ir::I64, MEMORY, at)),
            Ty::SharedFloats => {
                let bits = self.b.ins().atomic_load(ir::I64, MEMORY, at);
                Val::Float(self.b.ins().bitcast(ir::F64, MemFlagsData::new(), bits))
            }
            Ty::SharedBools => {
                let bits = self.b.ins().atomic_load(ir::I64, MEMORY, at);
                Val::Bool(self.b.ins().icmp_imm_s(IntCC::NotEqual, bits, 0))
            }
            _ => self.load_slot(at, START, &item),
        }
    }

    fn set_item(&mut self, array: Val, index: Val, item: Val) {
        if let (Val::Ref(address, ty), Val::Int(index)) = (&array, &index) {
            let fits = item_type(ty).and_then(|want| self.typed(item.clone(), &want).ok());
            if let Some(item) = fits {
                let at = self.item(*address, ty, *index);
                if is_shared_type(ty) {
                    let (_, bits, _) = self.parts(item);
                    self.b.ins().atomic_store(MEMORY, bits, at);
                } else {
                    self.store_slot(at, START, item);
                }
                return;
            }
        }
        self.help(Help::SetIndex, 0, &[array, index, item]);
    }

    fn push(&mut self, array: Val, item: Val) -> Val {
        if let Val::Ref(address, ty @ (Ty::Array | Ty::IntArray | Ty::FloatArray)) = &array {
            let fits = item_type(ty).and_then(|want| self.typed(item.clone(), &want).ok());
            if let Some(fitting) = fits {
                let length = self.length(*address, ty);
                let items = self.b.ins().load(ir::I64, MEMORY, *address, field(16));
                let room = self.b.ins().load(ir::I64, MEMORY, items, field(8));
                let full = self.b.ins().icmp(IntCC::Equal, length, room);
                let (out, on) = self.branch_cold(full);
                let done = self.b.create_block();
                self.b.switch_to_block(out);
                self.help(Help::Push, 0, &[array.clone(), item]);
                self.b.ins().jump(done, &[]);
                self.b.switch_to_block(on);
                let at = self.item_address(*address, ty, length);
                self.store_slot(at, START, fitting);
                let length = self.b.ins().iadd_imm_s(length, 1);
                self.b.ins().store(MEMORY, length, *address, field(8));
                self.b.ins().jump(done, &[]);
                self.b.switch_to_block(done);
                return Val::Nil;
            }
        }
        self.help(Help::Push, 0, &[array, item]);
        Val::Nil
    }

    // ---- Operators ----

    /// Let the VM do what the interpreter does.
    fn binary(&mut self, opcode: Opcode, left: Val, right: Val) -> Val {
        let which = BINARY.iter().position(|known| *known == opcode).unwrap();
        self.ask(Help::Binary, which as u32, &[left, right], &Ty::Any)
    }

    /// Both sides as floats, if both are numbers.
    fn floats(&mut self, left: &Val, right: &Val) -> Option<(Ir, Ir)> {
        let mut float = |value: &Val| match value {
            Val::Float(value) => Some(*value),
            Val::Int(value) => Some(self.b.ins().fcvt_from_sint(ir::F64, *value)),
            _ => None,
        };
        Some((float(left)?, float(right)?))
    }

    /// If a side isn't known to be an int but can be: check, and split into a block for two ints and
    /// one for anything else. Gives the ints. The first block is the current one.
    fn maybe_ints(&mut self, left: &Val, right: &Val) -> Option<(Ir, Ir, Block)> {
        let mut int = |value: &Val| match value {
            Val::Int(value) => Some((*value, None)),
            Val::Any(tag, bits, _) => {
                Some((*bits, Some(self.b.ins().icmp_imm_s(IntCC::Equal, *tag, INT as i64))))
            }
            _ => None,
        };
        let ((l, l_is), (r, r_is)) = (int(left)?, int(right)?);
        let both = match (l_is, r_is) {
            (Some(l), Some(r)) => self.b.ins().band(l, r),
            (Some(one), None) | (None, Some(one)) => one,
            (None, None) => return None,
        };
        let (ints, other) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(both, ints, &[], other, &[]);
        self.b.switch_to_block(ints);
        Some((l, r, other))
    }

    fn arithmetic(&mut self, opcode: Opcode, left: Val, right: Val) -> Val {
        match (&left, &right) {
            (Val::Int(l), Val::Int(r)) => return Val::Int(self.int_arithmetic(opcode, *l, *r)),
            (Val::Ref(_, Ty::Text), Val::Ref(_, Ty::Text)) if opcode == Opcode::Add => {
                return self.join(vec![left, right]);
            }
            _ => {}
        }
        if opcode != Opcode::Rem {
            if let Some((l, r)) = self.floats(&left, &right) {
                return Val::Float(match opcode {
                    Opcode::Add => self.b.ins().fadd(l, r),
                    Opcode::Sub => self.b.ins().fsub(l, r),
                    Opcode::Mul => self.b.ins().fmul(l, r),
                    _ => self.b.ins().fdiv(l, r),
                });
            }
        }
        let Some((l, r, other)) = self.maybe_ints(&left, &right) else {
            return self.binary(opcode, left, right);
        };
        let done = self.b.create_block();
        let [tag, bits, address] = [(); 3].map(|()| self.b.append_block_param(done, ir::I64));
        self.b.declare_value_needs_stack_map(address);
        let result = self.int_arithmetic(opcode, l, r);
        for result in [Some(Val::Int(result)), None] {
            let result = result.unwrap_or_else(|| {
                self.b.switch_to_block(other);
                self.binary(opcode, left.clone(), right.clone())
            });
            let (tag, bits, address) = self.parts(result);
            self.b.ins().jump(done, &[tag, bits, address].map(BlockArg::Value));
        }
        self.b.switch_to_block(done);
        Val::Any(tag, bits, address)
    }

    fn int_arithmetic(&mut self, opcode: Opcode, left: Ir, right: Ir) -> Ir {
        match opcode {
            Opcode::Add => self.b.ins().iadd(left, right),
            Opcode::Sub => self.b.ins().isub(left, right),
            Opcode::Mul => self.b.ins().imul(left, right),
            _ => self.divide(opcode, left, right),
        }
    }

    /// Integer `/` or `%`. Zero ends the process. The machine instruction faults when the smallest
    /// integer is divided by -1, so -1 goes another way: the answer wraps.
    fn divide(&mut self, opcode: Opcode, left: Ir, right: Ir) -> Ir {
        let zero = self.b.ins().icmp_imm_s(IntCC::Equal, right, 0);
        let function = self.name.clone();
        self.fail_if(zero, Failure::DivisionByZero { function }, &[]);

        let minus_one = self.b.ins().icmp_imm_s(IntCC::Equal, right, -1);
        let (rare, usual) = self.branch_cold(minus_one);
        let done = self.b.create_block();
        let result = self.b.append_block_param(done, ir::I64);

        self.b.switch_to_block(rare);
        let value = if opcode == Opcode::Div {
            self.b.ins().ineg(left)
        } else {
            self.number(0)
        };
        self.b.ins().jump(done, &[BlockArg::Value(value)]);

        self.b.switch_to_block(usual);
        let value = if opcode == Opcode::Div {
            self.b.ins().sdiv(left, right)
        } else {
            self.b.ins().srem(left, right)
        };
        self.b.ins().jump(done, &[BlockArg::Value(value)]);

        self.b.switch_to_block(done);
        result
    }

    fn compare(&mut self, opcode: Opcode, left: Val, right: Val) -> Ir {
        if matches!(opcode, Opcode::Eq | Opcode::Neq) {
            let equal = self.equal(left, right);
            return match opcode {
                Opcode::Eq => equal,
                _ => self.b.ins().bxor_imm_u(equal, 1),
            };
        }
        let (int, float) = match opcode {
            Opcode::Lt => (IntCC::SignedLessThan, FloatCC::LessThan),
            Opcode::Le => (IntCC::SignedLessThanOrEqual, FloatCC::LessThanOrEqual),
            Opcode::Gt => (IntCC::SignedGreaterThan, FloatCC::GreaterThan),
            _ => (IntCC::SignedGreaterThanOrEqual, FloatCC::GreaterThanOrEqual),
        };
        if let (Val::Int(l), Val::Int(r)) = (&left, &right) {
            return self.b.ins().icmp(int, *l, *r);
        }
        if let Some((l, r)) = self.floats(&left, &right) {
            return self.b.ins().fcmp(float, l, r);
        }
        if let Some((l, r, other)) = self.maybe_ints(&left, &right) {
            let done = self.b.create_block();
            let result = self.b.append_block_param(done, ir::I8);
            let ints = self.b.ins().icmp(int, l, r);
            self.b.ins().jump(done, &[BlockArg::Value(ints)]);
            self.b.switch_to_block(other);
            let Val::Any(_, bits, _) = self.binary(opcode, left, right) else { unreachable!() };
            let bits = self.b.ins().ireduce(ir::I8, bits);
            self.b.ins().jump(done, &[BlockArg::Value(bits)]);
            self.b.switch_to_block(done);
            return result;
        }
        if matches!(left, Val::Any(..)) || matches!(right, Val::Any(..)) {
            let Val::Any(_, bits, _) = self.binary(opcode, left, right) else { unreachable!() };
            return self.b.ins().ireduce(ir::I8, bits);
        }
        // Only numbers have an order.
        self.bool(false)
    }

    // ---- Patterns ----

    fn match_value(&mut self, pc: usize, ops: &[OperandType]) -> Result<(), Unsupported> {
        let value = self.value(&ops[0])?;
        for arm in ops[2..ops.len() - 1].chunks(2) {
            let OperandType::Pattern(pattern) = &arm[0] else {
                return Err("has a bad pattern".to_string());
            };
            let next = self.b.create_block();
            // The registers change only when the whole pattern fits.
            let mut found = Vec::new();
            self.pattern(&value, pattern, next, &mut found)?;
            for (register, value) in found {
                self.write_register(register, value)?;
            }
            let to = self.jump_target(pc, &arm[1])?;
            self.b.ins().jump(to, &[]);
            self.b.switch_to_block(next);
        }
        let to = self.jump_target(pc, &ops[ops.len() - 1])?;
        self.b.ins().jump(to, &[]);
        Ok(())
    }

    /// Go on in a new block if the condition holds, and to `other` if not.
    fn go_on_if(&mut self, condition: Ir, other: Block) {
        let on = self.b.create_block();
        self.b.ins().brif(condition, on, &[], other, &[]);
        self.b.switch_to_block(on);
    }

    fn go_on_if_not(&mut self, condition: Ir, other: Block) {
        let on = self.b.create_block();
        self.b.ins().brif(condition, other, &[], on, &[]);
        self.b.switch_to_block(on);
    }

    /// Never go on. What follows is dead code, but still has to be there.
    fn never_fits(&mut self, other: Block) {
        let no = self.bool(false);
        self.go_on_if(no, other);
    }

    /// The value as a `ty` if it is a plain one, or else on to `other`.
    fn plain(&mut self, value: &Val, ty: &Ty, other: Block) -> Option<Ir> {
        let value = match value {
            Val::Any(tag, _, _) => {
                let same = self.b.ins().icmp_imm_s(IntCC::Equal, *tag, tag_of(ty) as i64);
                self.go_on_if(same, other);
                self.unpack(value.clone(), ty)
            }
            value => value.clone(),
        };
        match (value, ty) {
            (Val::Int(value), Ty::Int) | (Val::Float(value), Ty::Float) => Some(value),
            _ => {
                self.never_fits(other);
                None
            }
        }
    }

    fn pattern(
        &mut self,
        value: &Val,
        pattern: &Pattern,
        other: Block,
        found: &mut Vec<(usize, Val)>,
    ) -> Result<(), Unsupported> {
        match pattern {
            Pattern::Wildcard => {}
            Pattern::Bind(register) => found.push((*register, value.clone())),
            Pattern::Literal(literal) => {
                let literal = self.constant(literal)?;
                let same = self.equal(value.clone(), literal);
                self.go_on_if(same, other);
            }
            Pattern::IntRange(start, end, inclusive) => {
                let Some(value) = self.plain(value, &Ty::Int, other) else { return Ok(()) };
                if let Some(start) = start {
                    let below = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, value, *start);
                    self.go_on_if_not(below, other);
                }
                if let Some(end) = end {
                    let beyond = if *inclusive { IntCC::SignedGreaterThan } else { IntCC::SignedGreaterThanOrEqual };
                    let beyond = self.b.ins().icmp_imm_s(beyond, value, *end);
                    self.go_on_if_not(beyond, other);
                }
            }
            Pattern::FloatRange(start, end, inclusive) => {
                let Some(value) = self.plain(value, &Ty::Float, other) else { return Ok(()) };
                if let Some(start) = start {
                    let start = self.b.ins().f64const(*start);
                    let below = self.b.ins().fcmp(FloatCC::LessThan, value, start);
                    self.go_on_if_not(below, other);
                }
                if let Some(end) = end {
                    let end = self.b.ins().f64const(*end);
                    let beyond = if *inclusive { FloatCC::GreaterThan } else { FloatCC::GreaterThanOrEqual };
                    let beyond = self.b.ins().fcmp(beyond, value, end);
                    self.go_on_if_not(beyond, other);
                }
            }
            Pattern::Tuple(items) => self.tuple(value, items, other, found)?,
            Pattern::Object(properties) => self.object(value, properties, other, found)?,
            Pattern::Array(_) | Pattern::IntArray(_) | Pattern::FloatArray(_) => {
                return Err("takes an array apart".to_string());
            }
        }
        Ok(())
    }

    /// The header of the object that the value is, or else on to `other`.
    fn header_of(&mut self, value: &Val, other: Block) -> (Ir, Ir) {
        let (tag, _, address) = self.parts(value.clone());
        let is_object = self.b.ins().icmp_imm_s(IntCC::Equal, tag, REF as i64);
        self.go_on_if(is_object, other);
        (address, self.b.ins().load(ir::I64, MEMORY, address, field(0)))
    }

    fn tuple(
        &mut self,
        value: &Val,
        items: &[Pattern],
        other: Block,
        found: &mut Vec<(usize, Val)>,
    ) -> Result<(), Unsupported> {
        let array = match value {
            Val::Any(..) => {
                let (address, header_word) = self.header_of(value, other);
                let first = self.b.ins().iadd_imm_s(header_word, -(header(ARRAY, 0) as i64));
                let last = (header(FLOAT_ARRAY, 0) - header(ARRAY, 0)) as i64;
                let is_array = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThanOrEqual, first, last);
                self.go_on_if(is_array, other);
                address
            }
            Val::Ref(array, Ty::Array | Ty::IntArray | Ty::FloatArray) => *array,
            _ => {
                self.never_fits(other);
                return Ok(());
            }
        };
        // It is in the same place for all three kinds of array.
        let length = self.b.ins().load(ir::I64, MEMORY, array, field(8));
        let same = self.b.ins().icmp_imm_s(IntCC::Equal, length, items.len() as i64);
        self.go_on_if(same, other);
        for (i, pattern) in items.iter().enumerate() {
            if *pattern != Pattern::Wildcard {
                let index = Val::Int(self.number(i as i64));
                let item = self.get_item(value.clone(), index);
                // The checker gives every item of a tuple the type `any`.
                let item = self.to_any(item);
                self.pattern(&item, pattern, other, found)?;
            }
        }
        Ok(())
    }

    fn object(
        &mut self,
        value: &Val,
        properties: &[(String, Pattern)],
        other: Block,
        found: &mut Vec<(usize, Val)>,
    ) -> Result<(), Unsupported> {
        let literal = |wanted: &str| {
            properties.iter().find_map(|(name, pattern)| match pattern {
                Pattern::Literal(Value::String(text)) if name == wanted => Some(text.as_str()),
                _ => None,
            })
        };
        // A pattern can name the type of a value whose type isn't known.
        let known = literal("@").and_then(|name| self.layout(name).ok());
        let was_any = matches!(value, Val::Any(..));
        let value = match value {
            Val::Any(_, _, address) => {
                let (_, header_word) = self.header_of(value, other);
                match known {
                    Some(layout) => {
                        let right = self.header_is(header_word, &Ty::Named(layout));
                        self.go_on_if(right, other);
                        Val::Ref(*address, Ty::Named(layout))
                    }
                    None => {
                        let object = self.b.ins().band_imm_u(header_word, 0xffff);
                        let is_object = self.b.ins().icmp_imm_s(IntCC::Equal, object, header(OBJECT, 0) as i64);
                        let is_record = self.b.ins().icmp_imm_s(IntCC::Equal, object, header(RECORD, 0) as i64);
                        let either = self.b.ins().bor(is_object, is_record);
                        self.go_on_if(either, other);
                        value.clone()
                    }
                }
            }
            Val::Ref(object, Ty::Named(_)) => {
                let ty = value_type(value);
                self.check_object(*object, &ty);
                value.clone()
            }
            _ => {
                self.never_fits(other);
                return Ok(());
            }
        };

        let mut shape = None;
        let mut type_name = None;
        if let Val::Ref(object, Ty::Named(layout)) = &value {
            let of = &self.build.facts.program.layouts[*layout as usize];
            if let LayoutKind::Struct(_) = of.kind {
                shape = Some(self.build.runtime.shapes.of_layout(*layout).start);
            } else {
                type_name = Some(of.name.clone());
                if let Some(variant) = literal("@@") {
                    shape = self.build.runtime.shapes.of_variant(*layout, variant);
                    let Some(shape) = shape else {
                        self.never_fits(other);
                        return Ok(());
                    };
                    let header_word = self.b.ins().load(ir::I64, MEMORY, *object, field(0));
                    let want = header(OBJECT, shape as u32) as i64;
                    let same = self.b.ins().icmp_imm_s(IntCC::Equal, header_word, want);
                    self.go_on_if(same, other);
                }
            }
        }
        for (name, pattern) in properties {
            let is_literal = matches!(pattern, Pattern::Literal(Value::String(_)));
            if type_name.is_some() && is_literal && (name == "@" && type_name.as_deref() == literal("@") || name == "@@") {
                continue;
            }
            let slot = shape.and_then(|shape| {
                let shape = &self.build.runtime.shapes.shapes[shape];
                match name.strip_prefix("@payload_") {
                    Some(index) => shape.slots.get(index.parse::<usize>().ok()?).cloned(),
                    None => shape.field(name).cloned(),
                }
            });
            let property = match (&value, slot) {
                (Val::Ref(object, _), Some(slot)) => {
                    let property = self.load_slot(*object, slot.offset, &slot.ty);
                    // The checker didn't know the type, so its register is `any`.
                    if was_any { self.to_any(property) } else { property }
                }
                _ if self.build.facts.is_method(name) => {
                    return Err(format!("looks for '{}' in a value", name));
                }
                _ => {
                    let id = self.build.name(name);
                    let property = self.ask(Help::Find, id, &[value.clone()], &Ty::Any);
                    let Val::Any(tag, _, _) = property else { unreachable!() };
                    let missing = self.b.ins().icmp_imm_s(IntCC::Equal, tag, MISSING as i64);
                    self.go_on_if_not(missing, other);
                    property
                }
            };
            self.pattern(&property, pattern, other, found)?;
        }
        Ok(())
    }
}

/// The type of the items, for arrays.
fn item_type(ty: &Ty) -> Option<Ty> {
    match ty {
        Ty::Array => Some(Ty::Any),
        Ty::IntArray | Ty::SharedInts => Some(Ty::Int),
        Ty::FloatArray | Ty::SharedFloats => Some(Ty::Float),
        Ty::SharedBools => Some(Ty::Bool),
        _ => None,
    }
}

/// Is this a shared array, whose items are words in a shared block?
fn is_shared_type(ty: &Ty) -> bool {
    matches!(ty, Ty::SharedInts | Ty::SharedFloats | Ty::SharedBools)
}

fn value_type(value: &Val) -> Ty {
    match value {
        Val::Nil => Ty::Nil,
        Val::Int(_) => Ty::Int,
        Val::Float(_) => Ty::Float,
        Val::Bool(_) => Ty::Bool,
        Val::Ref(_, ty) => ty.clone(),
        Val::Any(..) => Ty::Any,
    }
}

/// The general instruction that a fast one stands for. The checker has already made sure that the
/// operands have the right types.
fn general_form(opcode: Opcode) -> Option<Opcode> {
    use Opcode::*;
    Some(match opcode {
        IAddRRR | IAddRCR | FAddRRR | FAddRCR => Add,
        ISubRRR | ISubRCR | ISubCRR | FSubRRR | FSubRCR | FSubCRR => Sub,
        IMulRRR | IMulRCR | FMulRRR | FMulRCR => Mul,
        IDivRCR | IDivCRR | FDivRRR | FDivRCR | FDivCRR => Div,
        IRemRCR | IRemCRR => Rem,
        IEqRRR | IEqRCR | FEqRRR | FEqRCR => Eq,
        ILtRRR | ILtRCR | ILtCRR | FLtRRR | FLtRCR | FLtCRR => Lt,
        IGtRRR | IGtRCR | IGtCRR | FGtRRR | FGtRCR | FGtCRR => Gt,
        _ => return None,
    })
}
