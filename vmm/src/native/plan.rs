//! Which functions can be native, and what is known about them before they are translated.
//!
//! A function stays in the interpreter if it uses an instruction that has no native form yet, or
//! refers to a function that stays there.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::ARGS;
use super::values::is_builtin_method;
use crate::builtin::properties::get_property;
use crate::bytecode::instruction::{Bytecode, Instruction, OperandType};
use crate::bytecode::opcode::Opcode;
use crate::bytecode::types::{FnTypes, Ty};
use crate::bytecode::verify::{self, Step, read_before_written};
use crate::lang::shared::Shared;
use crate::lang::types::{Function, FunctionType, Value};

/// Why a function stays in the interpreter.
pub(super) type Unsupported = String;

const MAX_INSTRUCTIONS: usize = 50_000;

/// Built-in functions that take copies of their arguments, and give a value with a native form.
const BUILTINS: &[&str] = &[
    "println", "print", "time", "len", "format", "to_string", "str_split", "str_slice", "str_trim",
    "str_trim_start", "str_trim_end", "str_starts_with", "str_ends_with", "str_index_of", "str_replace",
    "str_char_at", "str_repeat", "str_to_int", "str_len", "json_stringify", "read_file", "write_file",
    "file_exists", "read_line", "read_stdin", "tcp_listen", "tcp_accept", "tcp_recv", "tcp_send", "tcp_close",
    "tcp_connect", "sqrt", "sin", "cos", "tan", "abs", "int_div", "__fail", "freeze", "thaw", "is_frozen", "static_init", "static_get", "static_get_frozen",
];

/// The shared-memory built-ins (`lang::sync`). Native code asks the VM for each: some of them wait,
/// and the VM parks the process and runs the step again when it wakes.
pub(super) const SYNC_BUILTINS: &[&str] = &[
    "cell", "cell_get", "cell_set", "cell_swap_if", "cell_lock", "cell_read", "cell_unlock", "cell_store", "cell_release",
    "cell_wait_free", "signal", "signal_fire", "signal_wait", "signal_enlist", "ticket_wait", "ticket_cancel", "claim_release", "claim_closed", "receive_enlist", "signal_leave", "claim_value", "claim_done", "shared_static_init",
    "shared_static",
];

/// What a method call leads to.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Method {
    Function(usize),
    /// A method of a type object, which the function doesn't look at.
    Static(usize),
    Builtin(String),
    /// A method of a value whose type isn't known. The call looks at the value's type while it runs,
    /// and calls the method of that type.
    Dynamic(String),
}

/// The types whose values can be told apart while the program runs, apart from structs and enums.
pub(super) const BUILT_IN_TYPES: [Ty; 10] = [
    Ty::Int,
    Ty::Float,
    Ty::Bool,
    Ty::Text,
    Ty::Array,
    Ty::IntArray,
    Ty::FloatArray,
    Ty::SharedInts,
    Ty::SharedFloats,
    Ty::SharedBools,
];

pub(super) struct Plan<'a> {
    pub function: &'a Function,
    pub types: &'a FnTypes,
    pub steps: Vec<Step>,
    /// What each register holds. The register of a method holds the object it was taken from.
    pub registers: Vec<Ty>,
    /// The registers that some instruction reads. What goes into the others doesn't matter.
    pub read: HashSet<usize>,
    /// Registers that hold a method, only to call it.
    pub methods: HashMap<usize, Method>,
    /// Functions that this one calls or uses.
    pub needs: HashSet<usize>,
    /// The ones of `needs` that must be native: methods, and functions used as values. Native code
    /// can call the others through the VM if they stay interpreted (see `through_vm`).
    pub strict: HashSet<usize>,
    /// Functions that stay interpreted, which this one calls through the VM.
    pub vm_calls: HashSet<usize>,
    /// Functions that this one uses as values.
    pub values: HashSet<usize>,
    pub uses_this: bool,
}

impl Plan<'_> {
    pub fn captures(&self) -> bool {
        self.function.fn_type == FunctionType::Closure
    }
}

/// Facts about the whole program.
pub(super) struct Facts<'a> {
    pub bytecode: &'a Bytecode,
    pub indices: HashMap<&'a str, usize>,
    pub program: verify::Program,
    /// The names of all methods of structs and enums.
    methods: HashSet<String>,
}

impl<'a> Facts<'a> {
    pub fn new(bytecode: &'a Bytecode) -> Self {
        let layouts = bytecode.layouts.as_deref().unwrap_or_default();
        let mut methods = HashSet::new();
        for (_, object) in &bytecode.object_inits {
            for (name, property) in &object.read().unwrap().properties {
                if matches!(property.value, Value::Function(_)) {
                    methods.insert(name.clone());
                }
            }
        }
        Facts {
            bytecode,
            indices: bytecode.functions.iter().enumerate().map(|(i, f)| (f.name.as_str(), i)).collect(),
            program: verify::Program::new(bytecode, layouts),
            methods,
        }
    }

    /// Can this name lead to a method, if nothing is known about the object?
    pub fn is_method(&self, name: &str) -> bool {
        self.methods.contains(name) || is_builtin_method(name)
    }

    fn method_named(&self, function: &Value) -> Option<Method> {
        let Value::Function(function) = function else { return None };
        let function = function.read().unwrap();
        match self.indices.get(function.name.as_str()) {
            Some(index) if self.bytecode.functions[*index].types.is_some() => Some(Method::Function(*index)),
            _ if function.fn_type == FunctionType::Native => Some(Method::Builtin(function.name.clone())),
            _ => None,
        }
    }

    fn type_property(&self, ty: &str, name: &str) -> Option<Value> {
        let (_, object) = self.bytecode.object_inits.iter().find(|(object, _)| object == ty)?;
        object.read().unwrap().get_property(name)
    }

    /// The method of that name that values of a type have.
    fn method(&self, ty: &Ty, name: &str) -> Option<Method> {
        let sample = match ty {
            Ty::Int => Value::Int(0),
            Ty::Float => Value::Float(0.0),
            Ty::Bool => Value::Bool(false),
            Ty::Text => Value::String(String::new()),
            Ty::Array => Value::Array(Arc::default()),
            Ty::IntArray => Value::IntArray(Arc::default()),
            Ty::FloatArray => Value::FloatArray(Arc::default()),
            Ty::SharedInts => Value::SharedInts(Shared::from_ints(&[])),
            Ty::SharedFloats => Value::SharedFloats(Shared::from_floats(&[])),
            Ty::SharedBools => Value::SharedBools(Shared::from_ints(&[])),
            Ty::SharedStruct(id) => {
                let shape = crate::lang::shared::SharedShape::new(&self.program.layouts, *id).ok()?;
                return match name {
                    _ if shape.field(name).is_some() => None,
                    "add" => Some(Method::Builtin("shared_add".to_string())),
                    "swap_if" => Some(Method::Builtin("shared_swap_if".to_string())),
                    _ => None,
                };
            }
            Ty::Named(id) => {
                let layout = &self.program.layouts[*id as usize];
                if layout.field(name).is_some() {
                    return None;
                }
                return self.method_named(&self.type_property(&layout.name, name)?);
            }
            _ => return None,
        };
        self.method_named(&get_property(&sample, name, false)?)
    }

    /// Every type that has a method with this name, with the method.
    pub fn candidates(&self, name: &str) -> Vec<(Ty, Method)> {
        let named = (0..self.program.layouts.len()).map(|id| Ty::Named(id as u32));
        BUILT_IN_TYPES.into_iter().chain(named).filter_map(|ty| Some((ty.clone(), self.method(&ty, name)?))).collect()
    }

    /// The function behind a method that isn't a built-in one.
    pub fn method_index(&self, ty: &Ty, name: &str) -> Option<usize> {
        match self.method(ty, name) {
            Some(Method::Function(index)) => Some(index),
            _ => None,
        }
    }

    pub fn plan(&self, function: &'a Function) -> Result<Plan<'a>, Unsupported> {
        let Some(types) = &function.types else { return Err("is built in".to_string()) };
        if function.instructions.len() > MAX_INSTRUCTIONS {
            return Err("is too long".to_string());
        }
        if types.params.len() + 2 > ARGS {
            return Err("takes too many arguments".to_string());
        }
        let is_closure = function.fn_type == FunctionType::Closure;
        let steps: Vec<Step> = function
            .instructions
            .iter()
            .map(|inst| verify::step(&self.program, types, is_closure, inst))
            .collect::<Result<_, _>>()?;
        let mut plan = Plan {
            function,
            types,
            registers: types.registers.clone(),
            read: steps.iter().flat_map(|step| &step.uses).map(|read| read.register).collect(),
            methods: HashMap::new(),
            needs: HashSet::new(),
            strict: HashSet::new(),
            vm_calls: HashSet::new(),
            values: HashSet::new(),
            uses_this: false,
            steps,
        };
        self.find_methods(&mut plan)?;
        for inst in &function.instructions {
            self.check(&mut plan, inst)?;
        }
        plan.needs.extend(&plan.values);
        plan.strict.extend(&plan.values);
        Ok(plan)
    }

    /// Find the calls `object.name(...)`. The method is a register of its own in the bytecode.
    fn find_methods(&self, plan: &mut Plan) -> Result<(), Unsupported> {
        let code = &plan.function.instructions;
        let mut written: HashMap<usize, usize> = HashMap::new();
        let mut only_called = plan.read.clone();
        let mut only_owner = plan.read.clone();
        for (step, inst) in plan.steps.iter().zip(code) {
            for (register, _) in step.writes.iter().chain(step.jumps.iter().flat_map(|jump| &jump.writes)) {
                *written.entry(*register).or_default() += 1;
            }
            for read in &step.uses {
                if !(inst.opcode == Opcode::Call && read.operand == 0) {
                    only_called.remove(&read.register);
                }
                if inst.opcode != Opcode::GetProp {
                    only_owner.remove(&read.register);
                }
            }
        }

        // Registers that hold a type, only to take methods from it.
        let mut owners: HashMap<usize, &str> = HashMap::new();
        for inst in code {
            if let (Opcode::LoadConst, [OperandType::Property(ty), OperandType::Register(register)]) =
                (inst.opcode, inst.operands.as_slice())
            {
                if only_owner.contains(register) && written[register] == 1 {
                    owners.insert(*register, ty);
                }
            }
        }

        for inst in code {
            let (Opcode::GetProp, [object, OperandType::Property(name), OperandType::Register(to)]) =
                (inst.opcode, inst.operands.as_slice())
            else {
                continue;
            };
            let from_type = match object {
                OperandType::Register(register) => owners.get(register),
                _ => None,
            };
            if let Some(ty) = from_type {
                let method = self.type_property(ty, name).and_then(|method| self.method_named(&method));
                match method {
                    Some(Method::Function(index)) if only_called.contains(to) && written[to] == 1 => {
                        plan.methods.insert(*to, Method::Static(index));
                        plan.registers[*to] = Ty::Nil;
                    }
                    _ if !plan.read.contains(to) => {}
                    _ => return Err("uses a type as a value".to_string()),
                }
                continue;
            }
            let ty = self.operand_type(plan, object);
            let method = match self.method(&ty, name) {
                None if ty == Ty::Any && self.is_method(name) => Some(Method::Dynamic(name.clone())),
                method => method,
            };
            if let Some(method) = method {
                if only_called.contains(to) && written[to] == 1 {
                    plan.methods.insert(*to, method);
                    plan.registers[*to] = ty;
                }
            }
        }
        for register in owners.keys() {
            plan.read.remove(register);
        }

        // A path that calls the register before it holds the method must fail like the interpreter.
        let mut strict = vec![Ty::Any; plan.registers.len()];
        for register in plan.methods.keys() {
            strict[*register] = Ty::Nil;
        }
        if !read_before_written(&plan.steps, &strict)?.is_empty() {
            return Err("may call a method before it has looked it up".to_string());
        }
        Ok(())
    }

    pub fn operand_type(&self, plan: &Plan, operand: &OperandType) -> Ty {
        match operand {
            OperandType::Register(register) => plan.types.registers[*register].clone(),
            OperandType::Argument(index) => plan.types.params[*index].clone(),
            OperandType::This => plan.types.this.clone(),
            OperandType::SelfProc => Ty::Int,
            OperandType::Constant(value) => verify::constant_type(value).unwrap_or(Ty::Any),
            _ => Ty::Any,
        }
    }

    fn check(&self, plan: &mut Plan, inst: &Instruction) -> Result<(), Unsupported> {
        use Opcode::*;
        let ops = inst.operands.as_slice();
        plan.uses_this |= ops.contains(&OperandType::This);
        let dead = matches!(ops.last(), Some(OperandType::Register(to)) if !plan.read.contains(to));
        match inst.opcode {
            Spawn if !matches!(ops[0], OperandType::Function(_) | OperandType::Register(_)) => {
                return Err("spawns something that isn't a function".to_string());
            }
            Spawn if ops.len() - 3 > ARGS => return Err("spawns with too many arguments".to_string()),
            // vrka loads a function into a register before it calls the function by name.
            LoadConst if dead => {}
            LoadConst => match &ops[0] {
                OperandType::Function(name) => {
                    let index = self.indices[name.as_str()];
                    if self.bytecode.functions[index].types.is_none() {
                        return Err(format!("uses '{}' as a value", name));
                    }
                    plan.values.insert(index);
                }
                OperandType::Property(_) => return Err("uses a type as a value".to_string()),
                _ => {}
            },
            MakeClosure => {
                if let OperandType::Function(name) = &ops[0] {
                    plan.values.insert(self.indices[name.as_str()]);
                }
            }
            GetProp if !dead => {
                let (OperandType::Property(name), OperandType::Register(to)) = (&ops[1], &ops[2]) else {
                    return Err("has a bad property access".to_string());
                };
                if plan.methods.contains_key(to) {
                    return Ok(());
                }
                let ty = self.operand_type(plan, &ops[0]);
                match self.method(&ty, name) {
                    Some(Method::Function(index)) => {
                        plan.values.insert(index);
                    }
                    Some(_) => return Err(format!("uses the method '{}' as a value", name)),
                    None if ty == Ty::Any && self.is_method(name) => {
                        return Err(format!("looks up '{}' on a value of unknown type", name));
                    }
                    None => {}
                }
            }
            SetProp => {
                let OperandType::Property(name) = &ops[1] else {
                    return Err("has a bad property access".to_string());
                };
                let is_field = match self.operand_type(plan, &ops[0]) {
                    Ty::Named(id) => self.bytecode.layouts.as_ref().is_some_and(|layouts| {
                        layouts[id as usize].field(name).is_some()
                    }),
                    _ => false,
                };
                // Native objects have no room for a method of their own.
                if !is_field && self.methods.contains(name) {
                    return Err(format!("sets '{}', which is the name of a method", name));
                }
            }
            Call => match &ops[0] {
                OperandType::Function(name) => {
                    let index = self.indices[name.as_str()];
                    if self.bytecode.functions[index].types.is_some() {
                        plan.needs.insert(index);
                    } else {
                        builtin(name, ops.len() - 3)?;
                    }
                }
                OperandType::Register(register) => match plan.methods.get(register) {
                    Some(Method::Function(index) | Method::Static(index)) => {
                        plan.needs.insert(*index);
                        plan.strict.insert(*index);
                    }
                    Some(Method::Builtin(name)) => builtin(name, ops.len() - 2)?,
                    Some(Method::Dynamic(name)) => {
                        for (_, method) in self.candidates(name) {
                            match method {
                                Method::Function(index) => {
                                    plan.needs.insert(index);
                                    plan.strict.insert(index);
                                }
                                Method::Builtin(name) => builtin(&name, ops.len() - 2)?,
                                _ => {}
                            }
                        }
                    }
                    None => {}
                },
                _ => {}
            },
            _ => {}
        }
        Ok(())
    }
}

/// Can native code call this function through the VM when it stays interpreted?
///
/// Only if every value that goes in or comes out is one that needs no copy to stay the same value:
/// a number, a bool, nil, a text, or a shared array or struct. A copy of anything that can change would hide
/// the changes from one side, so a caller that passes such values stays interpreted too.
pub(super) fn through_vm(function: &Function) -> bool {
    let crosses = |ty: &Ty| {
        matches!(
            ty,
            Ty::Nil
                | Ty::Int
                | Ty::Float
                | Ty::Bool
                | Ty::Text
                | Ty::SharedInts
                | Ty::SharedFloats
                | Ty::SharedBools
                | Ty::SharedStruct(_)
        )
    };
    function.fn_type == FunctionType::Regular
        && function.types.as_ref().is_some_and(|types| {
            types.params.len() <= ARGS && types.params.iter().all(crosses) && crosses(&types.ret)
        })
}

/// Can native code call this built-in function with this many arguments?
fn builtin(name: &str, args: usize) -> Result<(), Unsupported> {
    let known = match name {
        "push" | "get" => args == 2,
        "pop" => args == 1,
        "shared_add" => args == 3,
        "shared_swap_if" => args == 4,
        _ => (BUILTINS.contains(&name) || SYNC_BUILTINS.contains(&name)) && args <= ARGS,
    };
    if known { Ok(()) } else { Err(format!("calls '{}'", name)) }
}
