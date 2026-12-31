//! Checked bytecode to machine code, with Cranelift.
//!
//! A function qualifies when its parameters, result and registers hold only numbers, booleans and
//! nil, and it only calls functions that qualify. Everything else stays in the interpreter.
//!
//! Each instruction does what the interpreter does for it, errors included. The compiler starts from
//! the bytecode as the checker saw it, before the interpreter's own optimizer changes it.

use std::collections::{HashMap, HashSet};
use std::mem::{offset_of, transmute};

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::immediates::Offset32;
use cranelift_codegen::ir::{
    AbiParam, Block, BlockArg, FuncRef, InstBuilder, MemFlagsData, Signature, TrapCode, Type,
    Value as Ir, types as ir,
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::{ArenaMemoryProvider, JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module, default_libcall_names};

use super::stack::MAX_FRAME;
use super::{Context, Entry, EntryFn, Failure, NativeProgram, Status, switch, tag};
use crate::bytecode::instruction::{Bytecode, Instruction, OperandType};
use crate::bytecode::opcode::Opcode;
use crate::bytecode::types::{FnTypes, Ty};
use crate::bytecode::verify::target;
use crate::lang::types::{Function, FunctionType, Value};

/// Address space for the machine code of one program.
const CODE_SIZE: usize = 256 << 20;
const MAX_INSTRUCTIONS: usize = 50_000;

/// The memory that holds the machine code.
pub(super) struct Code(Option<JITModule>);

// SAFETY: after `compile` the module is only kept for its memory, and freed.
unsafe impl Send for Code {}
unsafe impl Sync for Code {}

impl Drop for Code {
    fn drop(&mut self) {
        if let Some(module) = self.0.take() {
            // SAFETY: the VM drops its program after every process, so nothing runs this code.
            unsafe { module.free_memory() };
        }
    }
}

/// Why a function stays in the interpreter.
type Unsupported = String;

pub(super) fn compile(bytecode: &Bytecode) -> Result<NativeProgram, String> {
    let mut skipped: HashMap<usize, Unsupported> = HashMap::new();
    let mut callees: HashMap<usize, Vec<&str>> = HashMap::new();
    let indices: HashMap<&str, usize> =
        bytecode.functions.iter().enumerate().map(|(i, f)| (f.name.as_str(), i)).collect();
    for (i, function) in bytecode.functions.iter().enumerate() {
        match qualifies(function) {
            Ok(calls) => {
                callees.insert(i, calls);
            }
            Err(reason) => {
                skipped.insert(i, reason);
            }
        }
    }

    loop {
        skip_callers(&mut skipped, &callees, &indices);
        match build(bytecode, &indices, &skipped)? {
            Built::Program(program) => return Ok(program),
            Built::Failed(function, reason) => {
                skipped.insert(function, reason);
            }
        }
    }
}

/// A function can't be native if it calls one that isn't.
fn skip_callers(
    skipped: &mut HashMap<usize, Unsupported>,
    callees: &HashMap<usize, Vec<&str>>,
    indices: &HashMap<&str, usize>,
) {
    loop {
        let before = skipped.len();
        for (caller, calls) in callees {
            if skipped.contains_key(caller) {
                continue;
            }
            if let Some(callee) = calls.iter().find(|name| skipped.contains_key(&indices[*name])) {
                skipped.insert(*caller, format!("calls '{}'", callee));
            }
        }
        if skipped.len() == before {
            return;
        }
    }
}

/// Check what can be seen without compiling. Returns the functions it calls.
fn qualifies(function: &Function) -> Result<Vec<&str>, Unsupported> {
    let types = match (&function.fn_type, &function.types) {
        (FunctionType::Regular, Some(types)) => types,
        (FunctionType::Closure, _) => return Err("captures values".to_string()),
        _ => return Err("is built in".to_string()),
    };
    if types.this != Ty::Any {
        return Err("is a method".to_string());
    }
    if function.instructions.len() > MAX_INSTRUCTIONS {
        return Err("is too long".to_string());
    }
    for ty in types.params.iter().chain([&types.ret]) {
        tag(ty).ok_or_else(|| format!("takes or returns {}", ty))?;
    }
    let read = registers_read(function);
    for (register, ty) in types.registers.iter().enumerate() {
        if read.contains(&register) && *ty != Ty::Any && tag(ty).is_none() {
            return Err(format!("uses {}", ty));
        }
    }
    let mut calls = Vec::new();
    for inst in &function.instructions {
        if !supported(inst.opcode) {
            return Err(format!("uses '{}'", inst.opcode.as_str()));
        }
        if is_dead_load(inst, &read) {
            continue;
        }
        let mut operands = inst.operands.as_slice();
        if inst.opcode == Opcode::Call {
            match &operands[0] {
                OperandType::Function(name) => calls.push(name.as_str()),
                _ => return Err("calls a function value".to_string()),
            }
            operands = &operands[1..];
        }
        if inst.opcode != Opcode::Trap && !operands.iter().all(is_plain) {
            return Err("uses a value that isn't a number or bool".to_string());
        }
    }
    Ok(calls)
}

fn supported(opcode: Opcode) -> bool {
    use Opcode::*;
    general_form(opcode).is_some()
        || matches!(
            opcode,
            Nop | Trap | LoadConst | Cast | Jump | JumpTrue | JumpFalse | Ret | Call | Add | Sub | Mul
                | Div | Rem | Eq | Neq | Lt | Le | Gt | Ge | And | Or | Not
        )
}

/// The register an instruction writes. Only for instructions that are `supported`.
fn written(inst: &Instruction) -> Option<usize> {
    use Opcode::*;
    match (inst.opcode, inst.operands.last()) {
        (Nop | Trap | Jump | JumpTrue | JumpFalse | Ret, _) => None,
        (_, Some(OperandType::Register(register))) => Some(*register),
        _ => None,
    }
}

/// The registers that some instruction reads. What goes into the others doesn't matter.
fn registers_read(function: &Function) -> HashSet<usize> {
    let mut read = HashSet::new();
    for inst in &function.instructions {
        let sources = inst.operands.len() - written(inst).map_or(0, |_| 1);
        for operand in &inst.operands[..sources] {
            if let OperandType::Register(register) = operand {
                read.insert(*register);
            }
        }
    }
    read
}

/// vrka loads a function into a register before it calls the function by name.
fn is_dead_load(inst: &Instruction, read: &HashSet<usize>) -> bool {
    inst.opcode == Opcode::LoadConst && written(inst).is_some_and(|register| !read.contains(&register))
}

fn is_plain(operand: &OperandType) -> bool {
    match operand {
        OperandType::Constant(value) => {
            matches!(value, Value::Nil | Value::Int(_) | Value::Float(_) | Value::Bool(_))
        }
        OperandType::Register(_)
        | OperandType::Argument(_)
        | OperandType::SelfProc
        | OperandType::Offset(_)
        | OperandType::Type(_) => true,
        _ => false,
    }
}

enum Built {
    Program(NativeProgram),
    /// This function can't be compiled after all.
    Failed(usize, Unsupported),
}

fn machine_type(ty: &Ty) -> Option<Type> {
    match ty {
        Ty::Int => Some(ir::I64),
        Ty::Float => Some(ir::F64),
        Ty::Bool => Some(ir::I8),
        _ => None,
    }
}

fn signature(module: &JITModule, types: &FnTypes) -> Signature {
    let mut sig = module.make_signature();
    sig.params.push(AbiParam::new(ir::I64));
    sig.params.extend(types.params.iter().filter_map(machine_type).map(AbiParam::new));
    sig.returns.extend(machine_type(&types.ret).map(AbiParam::new));
    sig
}

fn new_module() -> Result<JITModule, String> {
    let flags = [
        ("opt_level", "speed"),
        // Needed to learn the size of each frame.
        ("preserve_frame_pointers", "true"),
        ("enable_probestack", "false"),
        ("unwind_info", "false"),
    ];
    let mut builder =
        JITBuilder::with_flags(&flags, default_libcall_names()).map_err(|e| e.to_string())?;
    // One block, so that every call between functions is in range.
    let memory = ArenaMemoryProvider::new_with_size(CODE_SIZE).map_err(|e| e.to_string())?;
    builder.memory_provider(Box::new(memory));
    Ok(JITModule::new(builder))
}

fn build(
    bytecode: &Bytecode,
    indices: &HashMap<&str, usize>,
    skipped: &HashMap<usize, Unsupported>,
) -> Result<Built, String> {
    // Freed on every way out.
    let mut code = Code(Some(new_module()?));
    let module = code.0.as_mut().unwrap();
    let mut failures = Vec::new();

    let mut ids: HashMap<usize, FuncId> = HashMap::new();
    let native: Vec<usize> =
        (0..bytecode.functions.len()).filter(|i| !skipped.contains_key(i)).collect();
    for i in &native {
        let types = bytecode.functions[*i].types.as_ref().unwrap();
        let sig = signature(module, types);
        let id = module
            .declare_function(&format!("f{}", i), Linkage::Local, &sig)
            .map_err(|e| e.to_string())?;
        ids.insert(*i, id);
    }

    let mut frontend = FunctionBuilderContext::new();
    let mut context = module.make_context();
    let mut entry_ids = Vec::new();
    for i in &native {
        let function = &bytecode.functions[*i];
        let types = function.types.as_ref().unwrap();

        context.func.signature = signature(module, types);
        let builder = FunctionBuilder::new(&mut context.func, &mut frontend);
        let translator =
            Translator::new(builder, module, bytecode, indices, &ids, function, types, &mut failures);
        if let Err(reason) = translator.translate() {
            return Ok(Built::Failed(*i, reason));
        }
        if let Err(e) = module.define_function(ids[i], &mut context) {
            return Ok(Built::Failed(*i, format!("can't be compiled: {}", e)));
        }
        let frame = context
            .compiled_code()
            .and_then(|code| code.buffer.frame_layout())
            .map(|layout| layout.frame_to_fp_offset as usize);
        // The stack check at a function's start relies on this limit.
        if frame.is_none_or(|frame| frame + 64 > MAX_FRAME) {
            return Ok(Built::Failed(*i, "needs too much stack for one call".to_string()));
        }
        module.clear_context(&mut context);

        context.func.signature.params.push(AbiParam::new(ir::I64));
        let builder = FunctionBuilder::new(&mut context.func, &mut frontend);
        translate_entry(builder, module, ids[i], types);
        let id = module
            .declare_function(&format!("e{}", i), Linkage::Local, &context.func.signature)
            .map_err(|e| e.to_string())?;
        module.define_function(id, &mut context).map_err(|e| e.to_string())?;
        module.clear_context(&mut context);
        entry_ids.push((*i, id, types));
    }
    module.finalize_definitions().map_err(|e| e.to_string())?;

    let mut entries: Vec<Option<Entry>> = bytecode.functions.iter().map(|_| None).collect();
    for (i, id, types) in entry_ids {
        // SAFETY: `translate_entry` made this function with exactly this signature.
        let run =
            unsafe { transmute::<*const u8, EntryFn>(module.get_finalized_function(id)) };
        let ret_tag = tag(&types.ret).unwrap() as u64;
        entries[i] = Some(Entry { run, params: types.params.clone(), ret_tag });
    }
    let mut reasons: Vec<_> = skipped.iter().collect();
    reasons.sort();
    Ok(Built::Program(NativeProgram {
        entries,
        failures,
        skipped: reasons
            .into_iter()
            .map(|(i, reason)| (bytecode.functions[*i].name.clone(), reason.clone()))
            .collect(),
        stacks: Default::default(),
        _code: code,
    }))
}

const CONTEXT: MemFlagsData = MemFlagsData::trusted();

fn field(offset: usize) -> Offset32 {
    Offset32::new(offset as i32)
}

/// The function that the VM calls: it loads the arguments, makes the call and stores the result.
fn translate_entry(mut b: FunctionBuilder, module: &mut JITModule, id: FuncId, types: &FnTypes) {
    let callee = module.declare_func_in_func(id, b.func);
    let block = b.create_block();
    b.append_block_params_for_function_params(block);
    b.switch_to_block(block);
    let context = b.block_params(block)[0];
    let from = b.ins().load(ir::I64, CONTEXT, context, field(offset_of!(Context, args)));
    let mut args = vec![context];
    for (i, ty) in types.params.iter().enumerate() {
        if let Some(ty) = machine_type(ty) {
            args.push(b.ins().load(ty, CONTEXT, from, field(i * 8)));
        }
    }
    let call = b.ins().call(callee, &args);
    if let Some(result) = b.inst_results(call).first().copied() {
        b.ins().store(CONTEXT, result, context, field(offset_of!(Context, result)));
    }
    b.ins().return_(&[]);
    b.seal_all_blocks();
    b.finalize(module.target_config());
}

/// A value while a function is compiled. The kind is known, except for `Any`.
#[derive(Clone, Copy)]
enum Val {
    Nil,
    Int(Ir),
    Float(Ir),
    Bool(Ir),
    /// A tag and the value's bits. The bits of nil are 0.
    Any(Ir, Ir),
}

/// Where a register lives.
#[derive(Clone, Copy)]
enum Reg {
    /// Never read, so writes to it are dropped.
    Unread,
    Nil,
    One(Variable),
    Any(Variable, Variable),
}

struct Translator<'a> {
    b: FunctionBuilder<'a>,
    module: &'a mut JITModule,
    bytecode: &'a Bytecode,
    indices: &'a HashMap<&'a str, usize>,
    ids: &'a HashMap<usize, FuncId>,
    function: &'a Function,
    types: &'a FnTypes,
    failures: &'a mut Vec<Failure>,
    context: Ir,
    registers: Vec<Reg>,
    read: HashSet<usize>,
    params: Vec<Val>,
    /// The block of each instruction that a jump lands on.
    blocks: HashMap<usize, Block>,
    callees: HashMap<usize, FuncRef>,
}

impl<'a> Translator<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        mut b: FunctionBuilder<'a>,
        module: &'a mut JITModule,
        bytecode: &'a Bytecode,
        indices: &'a HashMap<&'a str, usize>,
        ids: &'a HashMap<usize, FuncId>,
        function: &'a Function,
        types: &'a FnTypes,
        failures: &'a mut Vec<Failure>,
    ) -> Self {
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let mut values = b.block_params(entry).to_vec().into_iter();
        let context = values.next().unwrap();
        let params = types
            .params
            .iter()
            .map(|ty| match ty {
                Ty::Int => Val::Int(values.next().unwrap()),
                Ty::Float => Val::Float(values.next().unwrap()),
                Ty::Bool => Val::Bool(values.next().unwrap()),
                _ => Val::Nil,
            })
            .collect();
        let read = registers_read(function);
        let registers = types
            .registers
            .iter()
            .enumerate()
            .map(|(register, ty)| match (ty, machine_type(ty)) {
                _ if !read.contains(&register) => Reg::Unread,
                (_, Some(ty)) => Reg::One(b.declare_var(ty)),
                (Ty::Any, None) => Reg::Any(b.declare_var(ir::I64), b.declare_var(ir::I64)),
                _ => Reg::Nil,
            })
            .collect();
        Translator {
            b,
            module,
            bytecode,
            indices,
            ids,
            function,
            types,
            failures,
            context,
            registers,
            read,
            params,
            blocks: HashMap::new(),
            callees: HashMap::new(),
        }
    }

    fn translate(mut self) -> Result<(), Unsupported> {
        self.pay_and_check_stack();
        let zero = self.b.ins().iconst(ir::I64, 0);
        for register in self.registers.clone() {
            if let Reg::Any(tag, bits) = register {
                self.b.def_var(tag, zero);
                self.b.def_var(bits, zero);
            }
        }

        let code = &self.function.instructions;
        let mut landings = HashSet::from([0]);
        for (pc, inst) in code.iter().enumerate() {
            if let Some(offset) = jump_offset(inst) {
                landings.insert(target(pc, offset, code.len()).ok_or("a jump leaves the function")?);
            }
        }
        for pc in landings {
            let block = self.b.create_block();
            self.blocks.insert(pc, block);
        }
        self.b.ins().jump(self.blocks[&0], &[]);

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
        self.b.seal_all_blocks();
        self.b.finalize(self.module.target_config());
        Ok(())
    }

    // ---- Talking to the VM ----

    fn load(&mut self, ty: Type, offset: usize) -> Ir {
        self.b.ins().load(ty, CONTEXT, self.context, field(offset))
    }

    fn store(&mut self, value: Ir, offset: usize) {
        self.b.ins().store(CONTEXT, value, self.context, field(offset));
    }

    /// Switch to the worker's stack. After a yield, the call returns when the process is resumed.
    fn leave(&mut self) {
        let mut sig = self.module.make_signature();
        sig.params.push(AbiParam::new(ir::I64));
        let sig = self.b.import_signature(sig);
        let leave = self.b.ins().iconst(ir::I64, switch::leave as *const () as i64);
        self.b.ins().call_indirect(sig, leave, &[self.context]);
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
        let function = self.function.name.clone();
        self.fail_if(full, Failure::StackOverflow { function }, None);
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
    fn fail(&mut self, failure: Failure, tag: Option<Ir>) {
        self.failures.push(failure);
        let error = self.b.ins().iconst(ir::I32, self.failures.len() as i64 - 1);
        self.store(error, offset_of!(Context, error));
        if let Some(tag) = tag {
            self.store(tag, offset_of!(Context, error_tag));
        }
        let status = self.b.ins().iconst(ir::I32, Status::Failed as i64);
        self.store(status, offset_of!(Context, status));
        self.leave();
        // The VM never resumes a failed call.
        self.b.ins().trap(TrapCode::unwrap_user(1));
    }

    fn fail_if(&mut self, condition: Ir, failure: Failure, tag: Option<Ir>) {
        let (out, on) = self.branch_cold(condition);
        self.b.switch_to_block(out);
        self.fail(failure, tag);
        self.b.switch_to_block(on);
    }

    // ---- Values ----

    fn value(&mut self, operand: &OperandType) -> Result<Val, Unsupported> {
        Ok(match operand {
            OperandType::Register(register) => match self.registers[*register] {
                Reg::Nil | Reg::Unread => Val::Nil,
                Reg::Any(tag, bits) => Val::Any(self.b.use_var(tag), self.b.use_var(bits)),
                Reg::One(variable) => {
                    let value = self.b.use_var(variable);
                    match self.types.registers[*register] {
                        Ty::Int => Val::Int(value),
                        Ty::Float => Val::Float(value),
                        _ => Val::Bool(value),
                    }
                }
            },
            OperandType::Argument(index) => self.params[*index],
            OperandType::SelfProc => Val::Int(self.load(ir::I64, offset_of!(Context, pid))),
            OperandType::Constant(Value::Nil) => Val::Nil,
            OperandType::Constant(Value::Int(n)) => Val::Int(self.b.ins().iconst(ir::I64, *n)),
            OperandType::Constant(Value::Float(n)) => Val::Float(self.b.ins().f64const(*n)),
            OperandType::Constant(Value::Bool(n)) => {
                Val::Bool(self.b.ins().iconst(ir::I8, *n as i64))
            }
            _ => return Err("uses a value that isn't a number or bool".to_string()),
        })
    }

    fn to_any(&mut self, value: Val) -> (Ir, Ir) {
        let (ty, bits) = match value {
            Val::Any(tag, bits) => return (tag, bits),
            Val::Nil => (Ty::Nil, self.b.ins().iconst(ir::I64, 0)),
            Val::Int(value) => (Ty::Int, value),
            Val::Float(value) => {
                (Ty::Float, self.b.ins().bitcast(ir::I64, MemFlagsData::new(), value))
            }
            Val::Bool(value) => (Ty::Bool, self.b.ins().uextend(ir::I64, value)),
        };
        (self.b.ins().iconst(ir::I64, tag(&ty).unwrap()), bits)
    }

    /// Read the bits of an `any` value whose tag says it is a `ty`.
    fn unpack(&mut self, bits: Ir, ty: &Ty) -> Val {
        match ty {
            Ty::Int => Val::Int(bits),
            Ty::Float => Val::Float(self.b.ins().bitcast(ir::F64, MemFlagsData::new(), bits)),
            Ty::Bool => Val::Bool(self.b.ins().ireduce(ir::I8, bits)),
            _ => Val::Nil,
        }
    }

    fn write(&mut self, operand: &OperandType, value: Val) -> Result<(), Unsupported> {
        let OperandType::Register(register) = operand else {
            return Err("writes outside its registers".to_string());
        };
        match (self.registers[*register], value, &self.types.registers[*register]) {
            (Reg::Any(tag, bits), value, _) => {
                let (new_tag, new_bits) = self.to_any(value);
                self.b.def_var(tag, new_tag);
                self.b.def_var(bits, new_bits);
            }
            (Reg::Unread, _, _) | (Reg::Nil, Val::Nil, _) => {}
            (Reg::One(to), Val::Int(value), Ty::Int)
            | (Reg::One(to), Val::Float(value), Ty::Float)
            | (Reg::One(to), Val::Bool(value), Ty::Bool) => self.b.def_var(to, value),
            _ => return Err("writes a value of the wrong type".to_string()),
        }
        Ok(())
    }

    fn bool(&mut self, value: bool) -> Val {
        Val::Bool(self.b.ins().iconst(ir::I8, value as i64))
    }

    /// The interpreter's rule for conditions: nil, false and 0 are false.
    fn truthy(&mut self, value: Val) -> Ir {
        match value {
            Val::Nil => self.b.ins().iconst(ir::I8, 0),
            Val::Bool(value) => value,
            Val::Int(value) => self.b.ins().icmp_imm_s(IntCC::NotEqual, value, 0),
            Val::Float(_) => self.b.ins().iconst(ir::I8, 1),
            Val::Any(tag_value, bits) => {
                let float = tag(&Ty::Float).unwrap();
                let float = self.b.ins().icmp_imm_s(IntCC::Equal, tag_value, float);
                let nonzero = self.b.ins().icmp_imm_s(IntCC::NotEqual, bits, 0);
                self.b.ins().bor(float, nonzero)
            }
        }
    }

    // ---- Instructions ----

    /// Returns whether control can go on to the next instruction.
    fn instruction(&mut self, pc: usize, inst: &Instruction) -> Result<bool, Unsupported> {
        use Opcode::*;
        let ops = &inst.operands;
        match inst.opcode {
            Nop => {}
            Trap => {
                let message = match &ops[0] {
                    OperandType::Constant(Value::String(message)) => message.clone(),
                    _ => "trap".to_string(),
                };
                self.fail(Failure::Trap(message), None);
                return Ok(false);
            }
            LoadConst if is_dead_load(inst, &self.read) => {}
            LoadConst => {
                let value = self.value(&ops[0])?;
                self.write(&ops[1], value)?;
            }
            Cast => {
                let value = self.value(&ops[0])?;
                let OperandType::Type(ty) = &ops[1] else {
                    return Err("has a cast without a type".to_string());
                };
                let value = self.cast(value, ty)?;
                match value {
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
            Ret => {
                let value = match ops.first() {
                    Some(operand) => self.value(operand)?,
                    None => Val::Nil,
                };
                match (value, &self.types.ret) {
                    (Val::Nil, Ty::Nil) => self.b.ins().return_(&[]),
                    (Val::Int(value), Ty::Int)
                    | (Val::Float(value), Ty::Float)
                    | (Val::Bool(value), Ty::Bool) => self.b.ins().return_(&[value]),
                    _ => return Err("returns a value of the wrong type".to_string()),
                };
                return Ok(false);
            }
            Call => self.call(ops)?,
            Add | Sub | Mul | Div | Rem => {
                let left = self.value(&ops[0])?;
                let right = self.value(&ops[1])?;
                let result = self.arithmetic(inst.opcode, left, right)?;
                self.write(&ops[2], result)?;
            }
            Eq | Neq | Lt | Le | Gt | Ge => {
                let left = self.value(&ops[0])?;
                let right = self.value(&ops[1])?;
                let result = self.compare(inst.opcode, left, right)?;
                self.write(&ops[2], result)?;
            }
            And | Or => {
                let result = match (self.value(&ops[0])?, self.value(&ops[1])?) {
                    (Val::Bool(l), Val::Bool(r)) => Val::Bool(self.and_or(inst.opcode, l, r)),
                    (Val::Int(l), Val::Int(r)) => Val::Int(self.and_or(inst.opcode, l, r)),
                    (Val::Any(..), _) | (_, Val::Any(..)) => return Err(unknown(inst.opcode)),
                    _ => Val::Nil,
                };
                self.write(&ops[2], result)?;
            }
            Not => {
                let result = match self.value(&ops[0])? {
                    Val::Bool(value) => Val::Bool(self.b.ins().bxor_imm_u(value, 1)),
                    Val::Int(value) => Val::Int(self.b.ins().bnot(value)),
                    Val::Any(..) => return Err(unknown(inst.opcode)),
                    _ => Val::Nil,
                };
                self.write(&ops[1], result)?;
            }
            fast => {
                let Some(general) = general_form(fast) else {
                    return Err(format!("uses '{}'", fast.as_str()));
                };
                let left = self.value(&ops[0])?;
                let right = self.value(&ops[1])?;
                let result = match general {
                    Eq | Lt | Gt => self.compare(general, left, right)?,
                    _ => self.arithmetic(general, left, right)?,
                };
                self.write(&ops[2], result)?;
            }
        }
        Ok(true)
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
        let to = target(pc, *offset, self.function.instructions.len());
        to.and_then(|to| self.blocks.get(&to).copied()).ok_or_else(|| "has a bad jump".to_string())
    }

    /// `None` if the cast always fails.
    fn cast(&mut self, value: Val, ty: &Ty) -> Result<Option<Val>, Unsupported> {
        if *ty == Ty::Any {
            return Ok(Some(value));
        }
        let want = tag(ty).ok_or_else(|| format!("casts to {}", ty))?;
        let failure = Failure::Cast {
            function: self.function.name.clone(),
            expected: self.bytecode.type_name(ty),
        };
        let (have, bits) = self.to_any(value);
        if !matches!(value, Val::Any(..)) {
            let same = matches!(
                (value, ty),
                (Val::Nil, Ty::Nil) | (Val::Int(_), Ty::Int) | (Val::Float(_), Ty::Float) | (Val::Bool(_), Ty::Bool)
            );
            if same {
                return Ok(Some(value));
            }
            self.fail(failure, Some(have));
            return Ok(None);
        }
        let wrong = self.b.ins().icmp_imm_s(IntCC::NotEqual, have, want);
        self.fail_if(wrong, failure, Some(have));
        Ok(Some(self.unpack(bits, ty)))
    }

    fn call(&mut self, ops: &[OperandType]) -> Result<(), Unsupported> {
        let OperandType::Function(name) = &ops[0] else {
            return Err("calls a function value".to_string());
        };
        let index = self.indices[name.as_str()];
        let types = self.bytecode.functions[index].types.as_ref().unwrap();
        let mut args = vec![self.context];
        for (operand, ty) in ops[2..ops.len() - 1].iter().zip(&types.params) {
            let value = self.value(operand)?;
            match (value, ty) {
                (Val::Nil, Ty::Nil) => {}
                (Val::Int(value), Ty::Int)
                | (Val::Float(value), Ty::Float)
                | (Val::Bool(value), Ty::Bool) => args.push(value),
                _ => return Err("passes a value of the wrong type".to_string()),
            }
        }
        let callee = match self.callees.get(&index) {
            Some(callee) => *callee,
            None => {
                let callee = self.module.declare_func_in_func(self.ids[&index], self.b.func);
                self.callees.insert(index, callee);
                callee
            }
        };
        let call = self.b.ins().call(callee, &args);
        let result = self.b.inst_results(call).first().copied();
        let result = match (result, &types.ret) {
            (Some(value), Ty::Int) => Val::Int(value),
            (Some(value), Ty::Float) => Val::Float(value),
            (Some(value), Ty::Bool) => Val::Bool(value),
            _ => Val::Nil,
        };
        self.write(&ops[ops.len() - 1], result)
    }

    /// Both sides as floats, if both are numbers.
    fn floats(&mut self, left: Val, right: Val) -> Option<(Ir, Ir)> {
        let mut float = |value| match value {
            Val::Float(value) => Some(value),
            Val::Int(value) => Some(self.b.ins().fcvt_from_sint(ir::F64, value)),
            _ => None,
        };
        Some((float(left)?, float(right)?))
    }

    fn arithmetic(&mut self, opcode: Opcode, left: Val, right: Val) -> Result<Val, Unsupported> {
        if let (Val::Int(l), Val::Int(r)) = (left, right) {
            return Ok(Val::Int(match opcode {
                Opcode::Add => self.b.ins().iadd(l, r),
                Opcode::Sub => self.b.ins().isub(l, r),
                Opcode::Mul => self.b.ins().imul(l, r),
                _ => self.divide(opcode, l, r),
            }));
        }
        if matches!(left, Val::Any(..)) || matches!(right, Val::Any(..)) {
            return Err(unknown(opcode));
        }
        if opcode == Opcode::Rem {
            return match (left, right) {
                (Val::Float(_), Val::Float(_)) => Err("takes the remainder of floats".to_string()),
                _ => Ok(Val::Nil),
            };
        }
        let Some((l, r)) = self.floats(left, right) else {
            return Ok(Val::Nil);
        };
        Ok(Val::Float(match opcode {
            Opcode::Add => self.b.ins().fadd(l, r),
            Opcode::Sub => self.b.ins().fsub(l, r),
            Opcode::Mul => self.b.ins().fmul(l, r),
            _ => self.b.ins().fdiv(l, r),
        }))
    }

    /// Integer `/` or `%`. Zero ends the process. The machine instruction faults when the smallest
    /// integer is divided by -1, so -1 goes another way: the answer wraps.
    fn divide(&mut self, opcode: Opcode, left: Ir, right: Ir) -> Ir {
        let zero = self.b.ins().icmp_imm_s(IntCC::Equal, right, 0);
        let function = self.function.name.clone();
        self.fail_if(zero, Failure::DivisionByZero { function }, None);

        let minus_one = self.b.ins().icmp_imm_s(IntCC::Equal, right, -1);
        let (rare, usual) = self.branch_cold(minus_one);
        let done = self.b.create_block();
        let result = self.b.append_block_param(done, ir::I64);

        self.b.switch_to_block(rare);
        let value = if opcode == Opcode::Div {
            self.b.ins().ineg(left)
        } else {
            self.b.ins().iconst(ir::I64, 0)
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

    fn compare(&mut self, opcode: Opcode, left: Val, right: Val) -> Result<Val, Unsupported> {
        if matches!(opcode, Opcode::Eq | Opcode::Neq) {
            let equal = self.equal(left, right);
            return Ok(Val::Bool(match opcode {
                Opcode::Eq => equal,
                _ => self.b.ins().bxor_imm_u(equal, 1),
            }));
        }
        let (int, float) = match opcode {
            Opcode::Lt => (IntCC::SignedLessThan, FloatCC::LessThan),
            Opcode::Le => (IntCC::SignedLessThanOrEqual, FloatCC::LessThanOrEqual),
            Opcode::Gt => (IntCC::SignedGreaterThan, FloatCC::GreaterThan),
            _ => (IntCC::SignedGreaterThanOrEqual, FloatCC::GreaterThanOrEqual),
        };
        if let (Val::Int(l), Val::Int(r)) = (left, right) {
            return Ok(Val::Bool(self.b.ins().icmp(int, l, r)));
        }
        if matches!(left, Val::Any(..)) || matches!(right, Val::Any(..)) {
            return Err(unknown(opcode));
        }
        Ok(match self.floats(left, right) {
            Some((l, r)) => Val::Bool(self.b.ins().fcmp(float, l, r)),
            None => self.bool(false),
        })
    }

    /// `==`. Values of two kinds are never equal, not even 1 and 1.0.
    fn equal(&mut self, left: Val, right: Val) -> Ir {
        match (left, right) {
            (Val::Nil, Val::Nil) => self.b.ins().iconst(ir::I8, 1),
            (Val::Int(l), Val::Int(r)) | (Val::Bool(l), Val::Bool(r)) => {
                self.b.ins().icmp(IntCC::Equal, l, r)
            }
            (Val::Float(l), Val::Float(r)) => self.b.ins().fcmp(FloatCC::Equal, l, r),
            (Val::Any(..), _) | (_, Val::Any(..)) => {
                let (left_tag, left_bits) = self.to_any(left);
                let (right_tag, right_bits) = self.to_any(right);
                let same_tag = self.b.ins().icmp(IntCC::Equal, left_tag, right_tag);
                let same_bits = self.b.ins().icmp(IntCC::Equal, left_bits, right_bits);
                let flags = MemFlagsData::new();
                let l = self.b.ins().bitcast(ir::F64, flags, left_bits);
                let r = self.b.ins().bitcast(ir::F64, flags, right_bits);
                let same_float = self.b.ins().fcmp(FloatCC::Equal, l, r);
                let float = tag(&Ty::Float).unwrap();
                let is_float = self.b.ins().icmp_imm_s(IntCC::Equal, left_tag, float);
                let same = self.b.ins().select(is_float, same_float, same_bits);
                self.b.ins().band(same_tag, same)
            }
            _ => self.b.ins().iconst(ir::I8, 0),
        }
    }
}

fn unknown(opcode: Opcode) -> Unsupported {
    format!("uses '{}' on a value of unknown type", opcode.as_str())
}

fn jump_offset(inst: &Instruction) -> Option<i64> {
    let operand = match inst.opcode {
        Opcode::Jump => 0,
        Opcode::JumpTrue | Opcode::JumpFalse => 1,
        _ => return None,
    };
    match inst.operands.get(operand) {
        Some(OperandType::Offset(offset)) => Some(*offset),
        _ => None,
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
