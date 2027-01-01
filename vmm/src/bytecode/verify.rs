//! The load-time checker for typed bytecode.
//!
//! `step` holds the one typing rule of each instruction: what it reads, what it writes and where it
//! goes next. `verify` applies the rules to a whole file. A compiler can call `step` too, so both
//! sides agree on the rules.
//!
//! Only the instructions that `step` knows may appear in a typed function. The optimizer runs after
//! the check and may use the rest.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::bytecode::instruction::{Bytecode, Instruction, OperandType};
use crate::bytecode::opcode::Opcode;
use crate::bytecode::types::{FnTypes, Layout, LayoutKind, Ty};
use crate::lang::matcher::{ArrayPattern, ListSegment, Pattern};
use crate::lang::types::{Function, FunctionType, Value, parse_numeric_key};

const MAX_REGISTERS: usize = 1 << 16;
/// Limit on the memory the register-initialised check may use, in 64-bit words.
const MAX_FLOW_WORDS: usize = 1 << 25;

/// What a caller may know about a function.
#[derive(Clone, Debug)]
pub struct Callee {
    /// `None` for a native function: it takes and returns `any`.
    pub types: Option<Arc<FnTypes>>,
}

/// Everything outside a function that its instructions can name.
#[derive(Clone, Debug, Default)]
pub struct Program {
    pub functions: HashMap<String, Callee>,
    pub layouts: Vec<Arc<Layout>>,
    pub type_objects: HashSet<String>,
}

impl Program {
    pub fn new(bytecode: &Bytecode, layouts: &[Arc<Layout>]) -> Program {
        let functions = bytecode.functions.iter();
        Program {
            functions: functions.map(|f| (f.name.clone(), Callee { types: f.types.clone() })).collect(),
            layouts: layouts.to_vec(),
            type_objects: bytecode.object_inits.iter().map(|(name, _)| name.clone()).collect(),
        }
    }

    pub fn layout(&self, name: &str) -> Option<&Arc<Layout>> {
        self.layouts.iter().find(|layout| layout.name == name)
    }
}

/// A register that an instruction reads, and the type it needs.
#[derive(Clone, Debug, PartialEq)]
pub struct Use {
    /// The operand that names the register.
    pub operand: usize,
    /// The place in the operand's list, when the operand is a register list.
    pub item: Option<usize>,
    pub register: usize,
    pub want: Ty,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Jump {
    pub offset: i64,
    /// Registers written only when this jump is taken.
    pub writes: Vec<(usize, Ty)>,
}

/// The effect of one instruction.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Step {
    pub uses: Vec<Use>,
    pub writes: Vec<(usize, Ty)>,
    pub jumps: Vec<Jump>,
    /// Can control go on to the next instruction?
    pub falls_through: bool,
}

struct Rule<'a> {
    program: &'a Program,
    function: &'a FnTypes,
    is_closure: bool,
    operands: &'a [OperandType],
    step: Step,
}

/// The typing rule of `inst`, with registers typed as in `function`.
///
/// It returns an error if the instruction can't be right whatever its registers hold. The caller
/// still has to check each `Use` against the register's type, and each write.
pub fn step(
    program: &Program,
    function: &FnTypes,
    is_closure: bool,
    inst: &Instruction,
) -> Result<Step, String> {
    let mut rule = Rule {
        program,
        function,
        is_closure,
        operands: &inst.operands,
        step: Step { falls_through: true, ..Step::default() },
    };
    rule.apply(inst.opcode)?;
    Ok(rule.step)
}

#[derive(Clone, Copy, PartialEq)]
enum Side {
    Reg,
    Const,
}

/// The shape of a fast arithmetic or comparison instruction: its two operands, their type, and the
/// type of its result.
fn fast_shape(opcode: Opcode) -> Option<(Side, Side, Ty, Ty)> {
    use Opcode::*;
    use Side::{Const as C, Reg as R};
    Some(match opcode {
        IAddRRR | ISubRRR | IMulRRR => (R, R, Ty::Int, Ty::Int),
        IAddRCR | ISubRCR | IMulRCR | IDivRCR | IRemRCR => (R, C, Ty::Int, Ty::Int),
        ISubCRR | IDivCRR | IRemCRR => (C, R, Ty::Int, Ty::Int),
        IEqRRR | ILtRRR | IGtRRR => (R, R, Ty::Int, Ty::Bool),
        IEqRCR | ILtRCR | IGtRCR => (R, C, Ty::Int, Ty::Bool),
        ILtCRR | IGtCRR => (C, R, Ty::Int, Ty::Bool),
        FAddRRR | FSubRRR | FMulRRR | FDivRRR => (R, R, Ty::Float, Ty::Float),
        FAddRCR | FSubRCR | FMulRCR | FDivRCR => (R, C, Ty::Float, Ty::Float),
        FSubCRR | FDivCRR => (C, R, Ty::Float, Ty::Float),
        FEqRRR | FLtRRR | FGtRRR => (R, R, Ty::Float, Ty::Bool),
        FEqRCR | FLtRCR | FGtRCR => (R, C, Ty::Float, Ty::Bool),
        FLtCRR | FGtCRR => (C, R, Ty::Float, Ty::Bool),
        _ => return None,
    })
}

/// The type of a constant. Constants that hold objects or functions aren't allowed.
pub fn constant_type(value: &Value) -> Result<Ty, String> {
    match value {
        Value::Nil => Ok(Ty::Nil),
        Value::Int(_) => Ok(Ty::Int),
        Value::Float(_) => Ok(Ty::Float),
        Value::Bool(_) => Ok(Ty::Bool),
        Value::String(_) => Ok(Ty::Text),
        Value::IntArray(_) => Ok(Ty::IntArray),
        Value::FloatArray(_) => Ok(Ty::FloatArray),
        Value::Array(items) => {
            for item in items.read().unwrap().iter() {
                constant_type(item)?;
            }
            Ok(Ty::Array)
        }
        _ => Err("this kind of constant isn't allowed in typed code".to_string()),
    }
}

/// The result of a general arithmetic instruction. `Any` where the VM may give nil.
fn arithmetic_result(opcode: Opcode, left: &Ty, right: &Ty) -> Ty {
    let numbers = |ty: &Ty| matches!(ty, Ty::Int | Ty::Float);
    match opcode {
        Opcode::Add if *left == Ty::Text && *right == Ty::Text => Ty::Text,
        // Dividing an int by zero ends the process, so it has no result.
        _ if *left == Ty::Int && *right == Ty::Int => Ty::Int,
        Opcode::Add | Opcode::Sub | Opcode::Mul | Opcode::Div
            if numbers(left) && numbers(right) && (*left == Ty::Float || *right == Ty::Float) =>
        {
            Ty::Float
        }
        _ => Ty::Any,
    }
}

impl Rule<'_> {
    fn count(&self, n: usize) -> Result<(), String> {
        if self.operands.len() == n {
            Ok(())
        } else {
            Err(format!("needs {} operand(s), has {}", n, self.operands.len()))
        }
    }

    fn register_type(&self, register: usize) -> Result<Ty, String> {
        self.function
            .registers
            .get(register)
            .cloned()
            .ok_or_else(|| format!("register r{} doesn't exist", register))
    }

    /// Read operand `i` as a value that must have type `want`. Returns the type it has.
    fn read(&mut self, i: usize, want: Ty) -> Result<Ty, String> {
        let have = match self.operands.get(i) {
            Some(OperandType::Register(register)) => {
                let have = self.register_type(*register)?;
                self.step.uses.push(Use { operand: i, item: None, register: *register, want });
                return Ok(have);
            }
            Some(OperandType::Constant(value)) => constant_type(value)?,
            Some(OperandType::Argument(index)) => self
                .function
                .params
                .get(*index)
                .cloned()
                .ok_or_else(|| format!("argument {} doesn't exist", index))?,
            Some(OperandType::This) => self.function.this.clone(),
            Some(OperandType::SelfProc) => Ty::Int,
            Some(OperandType::Captured(_)) if self.is_closure => Ty::Any,
            _ => return Err(format!("operand {} must be a value", i)),
        };
        if have.flows_to(&want) {
            Ok(have)
        } else {
            Err(format!("operand {} is {}, but {} is needed", i, have, want))
        }
    }

    fn read_side(&mut self, i: usize, side: Side, want: Ty) -> Result<(), String> {
        let ok = match self.operands.get(i) {
            Some(OperandType::Register(_)) => side == Side::Reg,
            Some(OperandType::Constant(_)) => side == Side::Const,
            _ => false,
        };
        if !ok {
            return Err(format!("operand {} is of the wrong kind", i));
        }
        self.read(i, want).map(|_| ())
    }

    /// Read a list of registers. `wants` gives the type of each, or `None` for any number of `any`.
    fn read_list(&mut self, i: usize, wants: Option<&[Ty]>) -> Result<(), String> {
        let Some(OperandType::RegisterList(registers)) = self.operands.get(i) else {
            return Err(format!("operand {} must be a register list", i));
        };
        if let Some(wants) = wants {
            if wants.len() != registers.len() {
                return Err(format!("needs {} value(s), has {}", wants.len(), registers.len()));
            }
        }
        for (item, register) in registers.iter().enumerate() {
            self.register_type(*register)?;
            let want = wants.map_or(Ty::Any, |wants| wants[item].clone());
            self.step.uses.push(Use { operand: i, item: Some(item), register: *register, want });
        }
        Ok(())
    }

    fn write(&mut self, i: usize, ty: Ty) -> Result<(), String> {
        let Some(OperandType::Register(register)) = self.operands.get(i) else {
            return Err(format!("operand {} must be a register", i));
        };
        self.register_type(*register)?;
        self.step.writes.push((*register, ty));
        Ok(())
    }

    fn offset(&self, i: usize) -> Result<i64, String> {
        match self.operands.get(i) {
            Some(OperandType::Offset(offset)) => Ok(*offset),
            _ => Err(format!("operand {} must be an offset", i)),
        }
    }

    fn jump(&mut self, i: usize, writes: Vec<(usize, Ty)>) -> Result<(), String> {
        let offset = self.offset(i)?;
        self.step.jumps.push(Jump { offset, writes });
        Ok(())
    }

    fn property(&self, i: usize) -> Result<&str, String> {
        match self.operands.get(i) {
            Some(OperandType::Property(name)) => Ok(name),
            _ => Err(format!("operand {} must be a name", i)),
        }
    }

    fn text(&self, i: usize) -> Result<&str, String> {
        match self.operands.get(i) {
            Some(OperandType::Constant(Value::String(text))) => Ok(text),
            _ => Err(format!("operand {} must be constant text", i)),
        }
    }

    fn layout(&self, name: &str) -> Result<Arc<Layout>, String> {
        self.program.layout(name).cloned().ok_or_else(|| format!("type '{}' doesn't exist", name))
    }

    fn callee(&self, name: &str) -> Result<Option<Arc<FnTypes>>, String> {
        match self.program.functions.get(name) {
            Some(callee) => Ok(callee.types.clone()),
            None => Err(format!("function '{}' doesn't exist", name)),
        }
    }

    /// The operands of `call` and `spawn`. Returns the type of the result and the place it goes.
    fn call(&mut self) -> Result<(Ty, usize), String> {
        let count = self.offset(1)?;
        if count < 0 || self.operands.len() < 3 || count as usize != self.operands.len() - 3 {
            return Err("the argument count doesn't match the operands".to_string());
        }
        let count = count as usize;
        let (params, ret) = match &self.operands[0] {
            OperandType::Function(name) => match self.callee(name)? {
                Some(types) if types.this != Ty::Any => {
                    return Err(format!("'{}' is a method, so it needs an object", name));
                }
                Some(types) => (Some(types.params.clone()), types.ret.clone()),
                None => (None, Ty::Any),
            },
            _ => match self.read(0, Ty::Any)? {
                Ty::Fn(sig) => (Some(sig.params.clone()), sig.ret.clone()),
                _ => (None, Ty::Any),
            },
        };
        if let Some(params) = &params {
            if params.len() != count {
                return Err(format!("the function takes {} argument(s), got {}", params.len(), count));
            }
        }
        for i in 0..count {
            let want = params.as_ref().map_or(Ty::Any, |params| params[i].clone());
            self.read(2 + i, want)?;
        }
        Ok((ret, 2 + count))
    }

    fn apply(&mut self, opcode: Opcode) -> Result<(), String> {
        if let Some((left, right, operand, result)) = fast_shape(opcode) {
            self.count(3)?;
            self.read_side(0, left, operand.clone())?;
            self.read_side(1, right, operand)?;
            return self.write(2, result);
        }
        match opcode {
            Opcode::Nop => self.count(0),
            Opcode::Trap => {
                self.count(1)?;
                self.text(0)?;
                self.step.falls_through = false;
                Ok(())
            }
            Opcode::LoadConst => {
                self.count(2)?;
                let ty = match &self.operands[0] {
                    OperandType::Function(name) => {
                        self.callee(name)?.map_or(Ty::Any, |types| types.value_type())
                    }
                    OperandType::Property(name) => {
                        if !self.program.type_objects.contains(name) {
                            return Err(format!("type '{}' doesn't exist", name));
                        }
                        Ty::Any
                    }
                    _ => self.read(0, Ty::Any)?,
                };
                match &self.operands[1] {
                    OperandType::Captured(_) if self.is_closure => Ok(()),
                    _ => self.write(1, ty),
                }
            }
            Opcode::Cast => {
                self.count(3)?;
                self.read(0, Ty::Any)?;
                let OperandType::Type(ty) = &self.operands[1] else {
                    return Err("operand 1 must be a type".to_string());
                };
                check_type(ty, self.program.layouts.len())?;
                self.write(2, ty.clone())
            }
            Opcode::Jump => {
                self.count(1)?;
                self.step.falls_through = false;
                self.jump(0, vec![])
            }
            Opcode::JumpTrue | Opcode::JumpFalse => {
                self.count(2)?;
                self.read(0, Ty::Any)?;
                self.jump(1, vec![])
            }
            Opcode::Ret => {
                self.step.falls_through = false;
                let want = self.function.ret.clone();
                if self.operands.is_empty() {
                    if !Ty::Nil.flows_to(&want) {
                        return Err(format!("returns nil, but {} is needed", want));
                    }
                    return Ok(());
                }
                self.count(1)?;
                self.read(0, want).map(|_| ())
            }
            Opcode::Call => {
                let (ret, dst) = self.call()?;
                self.write(dst, ret)
            }
            Opcode::Spawn => {
                let (_, dst) = self.call()?;
                self.write(dst, Ty::Int)
            }
            Opcode::Send => {
                self.count(2)?;
                self.read(0, Ty::Any)?;
                self.read(1, Ty::Any).map(|_| ())
            }
            Opcode::Receive => {
                self.count(1)?;
                self.write(0, Ty::Any)
            }
            Opcode::RecvStart | Opcode::RecvNext | Opcode::RecvTake => self.count(0),
            Opcode::RecvHas => {
                self.count(1)?;
                self.write(0, Ty::Bool)
            }
            Opcode::RecvPeek => {
                self.count(1)?;
                self.write(0, Ty::Any)
            }
            Opcode::RecvWait => {
                self.count(2)?;
                self.read(0, Ty::Any)?;
                self.write(1, Ty::Bool)
            }
            Opcode::Add | Opcode::Sub | Opcode::Mul | Opcode::Div | Opcode::Rem => {
                self.count(3)?;
                let left = self.read(0, Ty::Any)?;
                let right = self.read(1, Ty::Any)?;
                self.write(2, arithmetic_result(opcode, &left, &right))
            }
            Opcode::Eq | Opcode::Neq | Opcode::Lt | Opcode::Le | Opcode::Gt | Opcode::Ge => {
                self.count(3)?;
                self.read(0, Ty::Any)?;
                self.read(1, Ty::Any)?;
                self.write(2, Ty::Bool)
            }
            Opcode::And | Opcode::Or => {
                self.count(3)?;
                let left = self.read(0, Ty::Any)?;
                let right = self.read(1, Ty::Any)?;
                let same = left == right && matches!(left, Ty::Bool | Ty::Int);
                self.write(2, if same { left } else { Ty::Any })
            }
            Opcode::Not => {
                self.count(2)?;
                let ty = self.read(0, Ty::Any)?;
                self.write(1, if matches!(ty, Ty::Bool | Ty::Int) { ty } else { Ty::Any })
            }
            Opcode::SConcatRRR => {
                self.count(3)?;
                self.read(0, Ty::Any)?;
                self.read(1, Ty::Any)?;
                self.write(2, Ty::Text)
            }
            Opcode::FormatValue => {
                if self.operands.len() != 2 {
                    self.count(3)?;
                }
                let dst = self.operands.len() - 1;
                for i in 0..dst {
                    self.read(i, Ty::Any)?;
                }
                self.write(dst, Ty::Text)
            }
            Opcode::BuildString => {
                let Some(dst) = self.operands.len().checked_sub(1) else {
                    return Err("needs a destination".to_string());
                };
                for i in 0..dst {
                    self.read(i, Ty::Any)?;
                }
                self.write(dst, Ty::Text)
            }
            Opcode::MakeEnv => {
                self.count(2)?;
                self.read_list(1, None)?;
                self.write(0, Ty::Array)
            }
            Opcode::MakeClosure => {
                self.count(3)?;
                let OperandType::Function(name) = &self.operands[0] else {
                    return Err("operand 0 must be a function".to_string());
                };
                let Some(types) = self.callee(name)? else {
                    return Err(format!("'{}' is native, so it can't capture values", name));
                };
                self.read(1, Ty::Array)?;
                self.write(2, types.value_type())
            }
            Opcode::NewObject => {
                self.count(1)?;
                self.write(0, Ty::Any)
            }
            Opcode::NewStruct => {
                self.count(3)?;
                let layout = self.layout(self.property(0)?)?;
                let LayoutKind::Struct(fields) = &layout.kind else {
                    return Err(format!("'{}' isn't a struct", layout.name));
                };
                let wants: Vec<Ty> = fields.iter().map(|(_, ty)| ty.clone()).collect();
                self.read_list(1, Some(&wants))?;
                self.write(2, Ty::Named(layout.id))
            }
            Opcode::EMakeEnum => {
                self.count(4)?;
                let layout = self.layout(self.text(0)?)?;
                let variant = self.text(1)?;
                let Some(payload) = layout.variant(variant) else {
                    return Err(format!("'{}' has no variant '{}'", layout.name, variant));
                };
                self.read_list(2, Some(payload))?;
                self.write(3, Ty::Named(layout.id))
            }
            Opcode::GetProp => {
                self.count(3)?;
                let object = self.read(0, Ty::Any)?;
                let name = self.property(1)?;
                let ty = match &object {
                    Ty::Named(id) => self.program.layouts[*id as usize].field(name).cloned(),
                    Ty::SharedStruct(id) => match shared_field(self.program, *id, name)? {
                        Some(ty) => Some(ty),
                        None if matches!(name, "add" | "swap_if") => None,
                        None => {
                            let layout = &self.program.layouts[*id as usize];
                            return Err(format!("shared {} has no field '{}'", layout.name, name));
                        }
                    },
                    Ty::Text
                    | Ty::Array
                    | Ty::IntArray
                    | Ty::FloatArray
                    | Ty::SharedInts
                    | Ty::SharedFloats
                    | Ty::SharedBools
                        if name == "length" =>
                    {
                        Some(Ty::Int)
                    }
                    _ => None,
                };
                self.write(2, ty.unwrap_or(Ty::Any))
            }
            Opcode::SetProp => {
                self.count(3)?;
                let object = self.read(0, Ty::Any)?;
                let name = self.property(1)?;
                if name.starts_with('@') {
                    return Err(format!("'{}' can't be changed", name));
                }
                let want = match &object {
                    Ty::Named(id) => self.program.layouts[*id as usize].field(name).cloned(),
                    // A struct field takes a struct of its type, or a shared one.
                    Ty::SharedStruct(id) => match shared_field(self.program, *id, name)? {
                        Some(Ty::SharedStruct(_)) => None,
                        Some(ty) => Some(ty),
                        None => {
                            let layout = &self.program.layouts[*id as usize];
                            return Err(format!("shared {} has no field '{}'", layout.name, name));
                        }
                    },
                    _ => None,
                };
                self.read(2, want.unwrap_or(Ty::Any)).map(|_| ())
            }
            Opcode::GetIndex => {
                self.count(3)?;
                let item = match self.read(0, Ty::Any)? {
                    // A place outside the array ends the process, so there is always an item.
                    Ty::IntArray | Ty::SharedInts => Ty::Int,
                    Ty::FloatArray | Ty::SharedFloats => Ty::Float,
                    Ty::SharedBools => Ty::Bool,
                    _ => Ty::Any,
                };
                self.read(1, Ty::Any)?;
                self.write(2, item)
            }
            Opcode::ArraySet => {
                self.count(3)?;
                for i in 0..3 {
                    self.read(i, Ty::Any)?;
                }
                Ok(())
            }
            Opcode::Share => {
                self.count(3)?;
                let value = self.read(0, Ty::Any)?;
                let ty = match &self.operands[1] {
                    OperandType::Type(Ty::Int) => Ty::SharedInts,
                    OperandType::Type(Ty::Float) => Ty::SharedFloats,
                    OperandType::Type(Ty::Bool) => Ty::SharedBools,
                    // A struct: its type is the value's.
                    OperandType::Type(Ty::Any) => match value {
                        Ty::Named(id) => {
                            crate::lang::shared::SharedShape::new(&self.program.layouts, id)?;
                            Ty::SharedStruct(id)
                        }
                        _ => Ty::Any,
                    },
                    _ => return Err("only int, float and bool items, or structs of them, can be shared".to_string()),
                };
                self.write(2, ty)
            }
            Opcode::ArrayLen => {
                self.count(2)?;
                self.read(0, Ty::Any)?;
                self.write(1, Ty::Int)
            }
            Opcode::NewIntArray | Opcode::NewFloatArray => {
                self.count(2)?;
                self.read(0, Ty::Int)?;
                self.write(1, if opcode == Opcode::NewIntArray { Ty::IntArray } else { Ty::FloatArray })
            }
            Opcode::IArrayGet | Opcode::FArrayGet => {
                self.count(3)?;
                let (array, item) = typed_array(opcode == Opcode::IArrayGet);
                self.read(0, array)?;
                self.read(1, Ty::Int)?;
                self.write(2, item)
            }
            Opcode::IArraySet | Opcode::FArraySet => {
                self.count(3)?;
                let (array, item) = typed_array(opcode == Opcode::IArraySet);
                self.read(0, array)?;
                self.read(1, Ty::Int)?;
                self.read(2, item).map(|_| ())
            }
            Opcode::Match => self.match_rule(),
            _ => Err("this instruction isn't allowed in typed code".to_string()),
        }
    }

    /// `match value, arm count, (pattern, offset)..., default offset`
    fn match_rule(&mut self) -> Result<(), String> {
        let value = self.read(0, Ty::Any)?;
        let arms = self.offset(1)?;
        let has_shape = usize::try_from(arms)
            .ok()
            .and_then(|arms| arms.checked_mul(2)?.checked_add(3))
            .is_some_and(|n| n == self.operands.len());
        if !has_shape {
            return Err("the arm count doesn't match the operands".to_string());
        }
        for arm in 0..arms as usize {
            let i = 2 + arm * 2;
            let OperandType::Pattern(pattern) = &self.operands[i] else {
                return Err(format!("operand {} must be a pattern", i));
            };
            let mut writes = Vec::new();
            self.pattern(pattern, &value, &mut writes)?;
            self.jump(i + 1, writes)?;
        }
        self.step.falls_through = false;
        self.jump(self.operands.len() - 1, vec![])
    }

    /// Collect the registers that a pattern binds, given the type of the value it looks at.
    fn pattern(&self, pattern: &Pattern, value: &Ty, writes: &mut Vec<(usize, Ty)>) -> Result<(), String> {
        match pattern {
            Pattern::Wildcard | Pattern::IntRange(..) | Pattern::FloatRange(..) => Ok(()),
            Pattern::Literal(literal) => constant_type(literal).map(|_| ()),
            Pattern::Bind(register) => {
                self.register_type(*register)?;
                writes.push((*register, value.clone()));
                Ok(())
            }
            Pattern::Tuple(items) => {
                items.iter().try_for_each(|item| self.pattern(item, &Ty::Any, writes))
            }
            Pattern::Object(properties) => {
                let layout = match value {
                    Ty::Named(id) => Some(&self.program.layouts[*id as usize]),
                    _ => None,
                };
                let variant = properties.iter().find_map(|(name, pattern)| match pattern {
                    Pattern::Literal(Value::String(variant)) if name == "@@" => Some(variant),
                    _ => None,
                });
                for (name, property) in properties {
                    let ty = layout.and_then(|layout| match name.strip_prefix("@payload_") {
                        Some(index) => layout.variant(variant?)?.get(index.parse::<usize>().ok()?),
                        None => layout.field(name),
                    });
                    self.pattern(property, ty.unwrap_or(&Ty::Any), writes)?;
                }
                Ok(())
            }
            Pattern::Array(ArrayPattern { segments })
            | Pattern::IntArray(ArrayPattern { segments })
            | Pattern::FloatArray(ArrayPattern { segments }) => {
                for segment in segments {
                    match segment {
                        ListSegment::Element(item) => self.pattern(item, &Ty::Any, writes)?,
                        ListSegment::Elements(items) => {
                            for item in items {
                                self.pattern(item, &Ty::Any, writes)?;
                            }
                        }
                        ListSegment::BindList(register) => {
                            self.register_type(*register)?;
                            writes.push((*register, Ty::Any));
                        }
                        ListSegment::WildcardList => {}
                    }
                }
                Ok(())
            }
        }
    }
}

fn typed_array(int: bool) -> (Ty, Ty) {
    if int { (Ty::IntArray, Ty::Int) } else { (Ty::FloatArray, Ty::Float) }
}

fn check_type(ty: &Ty, layouts: usize) -> Result<(), String> {
    match ty {
        Ty::Named(id) if *id as usize >= layouts => Err(format!("type#{} doesn't exist", id)),
        Ty::Fn(sig) => {
            sig.params.iter().try_for_each(|param| check_type(param, layouts))?;
            check_type(&sig.ret, layouts)
        }
        _ => Ok(()),
    }
}

/// Where a jump from `pc` lands, if that is inside the function.
pub fn target(pc: usize, offset: i64, length: usize) -> Option<usize> {
    let target = usize::try_from((pc as i64).checked_add(offset)?).ok()?;
    (target < length).then_some(target)
}

/// Typed registers that some path reads before it writes them, each with the place of the read.
/// Registers of type `any` start as nil, so they are always readable.
///
/// Every jump in `steps` must land inside the function.
pub fn read_before_written(steps: &[Step], registers: &[Ty]) -> Result<Vec<(usize, usize)>, String> {
    let words = registers.len().div_ceil(64);
    let mut start = vec![0u64; words];
    for (register, ty) in registers.iter().enumerate() {
        if *ty == Ty::Any {
            start[register / 64] |= 1 << (register % 64);
        }
    }
    // Keep the state only at the start and where a jump lands.
    let mut entries: HashMap<usize, Vec<u64>> = HashMap::from([(0, start)]);
    let mut work = vec![0];
    let mut found = Vec::new();
    let mut landings = HashSet::new();
    for (pc, step) in steps.iter().enumerate() {
        for jump in &step.jumps {
            landings.insert(target(pc, jump.offset, steps.len()).ok_or("a jump leaves the function")?);
        }
    }

    let arrive = |entries: &mut HashMap<usize, Vec<u64>>, work: &mut Vec<usize>, at: usize, state: &[u64]| {
        match entries.get_mut(&at) {
            Some(known) => {
                let mut changed = false;
                for (known, new) in known.iter_mut().zip(state) {
                    changed |= *known & !new != 0;
                    *known &= new;
                }
                if changed {
                    work.push(at);
                }
            }
            None => {
                entries.insert(at, state.to_vec());
                work.push(at);
            }
        }
    };
    let written = |state: &mut [u64], writes: &[(usize, Ty)]| {
        for (register, _) in writes {
            state[register / 64] |= 1 << (register % 64);
        }
    };

    while let Some(entry) = work.pop() {
        if entries.len().saturating_mul(words) > MAX_FLOW_WORDS {
            return Err("the function is too large to check".to_string());
        }
        let mut state = entries[&entry].clone();
        let mut pc = entry;
        loop {
            let step = &steps[pc];
            for read in &step.uses {
                if state[read.register / 64] & (1 << (read.register % 64)) == 0 {
                    found.push((read.register, pc));
                }
            }
            for jump in &step.jumps {
                let mut taken = state.clone();
                written(&mut taken, &jump.writes);
                let at = (pc as i64 + jump.offset) as usize;
                arrive(&mut entries, &mut work, at, &taken);
            }
            if !step.falls_through {
                break;
            }
            written(&mut state, &step.writes);
            pc += 1;
            if landings.contains(&pc) {
                arrive(&mut entries, &mut work, pc, &state);
                break;
            }
        }
    }
    Ok(found)
}

fn check_function(program: &Program, function: &Function, types: &FnTypes) -> Result<(), String> {
    if types.params.len() != function.argument_count {
        return Err("the parameter types don't match the argument count".to_string());
    }
    if types.registers.len() != function.register_count || function.register_count > MAX_REGISTERS {
        return Err("the register types don't match the register count".to_string());
    }
    for ty in types.params.iter().chain([&types.ret, &types.this]).chain(&types.registers) {
        check_type(ty, program.layouts.len())?;
    }

    let is_closure = function.fn_type == FunctionType::Closure;
    let length = function.instructions.len();
    let mut steps = Vec::with_capacity(length);
    for (pc, inst) in function.instructions.iter().enumerate() {
        let at = |message: String| format!("instruction {} ({}): {}", pc, inst.opcode.as_str(), message);
        let step = step(program, types, is_closure, inst).map_err(at)?;
        for read in &step.uses {
            let have = &types.registers[read.register];
            if !have.flows_to(&read.want) {
                return Err(at(format!("r{} is {}, but {} is needed", read.register, have, read.want)));
            }
        }
        for (register, ty) in step.writes.iter().chain(step.jumps.iter().flat_map(|jump| &jump.writes)) {
            let declared = &types.registers[*register];
            if !ty.flows_to(declared) {
                return Err(at(format!("writes {} to r{}, which is {}", ty, register, declared)));
            }
        }
        if step.jumps.iter().any(|jump| target(pc, jump.offset, length).is_none()) {
            return Err(at("jumps out of the function".to_string()));
        }
        steps.push(step);
    }
    if steps.last().is_none_or(|step| step.falls_through) {
        return Err("the code runs off the end".to_string());
    }
    if let Some((register, pc)) = read_before_written(&steps, &types.registers)?.first() {
        return Err(format!(
            "instruction {} ({}): r{} is read before it is written",
            pc,
            function.instructions[*pc].opcode.as_str(),
            register
        ));
    }
    Ok(())
}

fn check_layouts(bytecode: &Bytecode, layouts: &[Arc<Layout>]) -> Result<(), String> {
    let mut names = HashSet::new();
    for (index, layout) in layouts.iter().enumerate() {
        let wrong = |message: &str| format!("type '{}': {}", layout.name, message);
        if layout.id as usize != index || !names.insert(&layout.name) {
            return Err(wrong("listed twice"));
        }
        if !bytecode.object_inits.iter().any(|(name, _)| *name == layout.name) {
            return Err(wrong("has no method table"));
        }
        let mut members = HashSet::new();
        match &layout.kind {
            LayoutKind::Struct(fields) => {
                for (name, ty) in fields {
                    if name.starts_with('@') || parse_numeric_key(name).is_some() || !members.insert(name) {
                        return Err(wrong(&format!("bad field '{}'", name)));
                    }
                    check_type(ty, layouts.len()).map_err(|e| wrong(&e))?;
                }
            }
            LayoutKind::Enum(variants) => {
                for (name, payload) in variants {
                    if !members.insert(name) {
                        return Err(wrong(&format!("bad variant '{}'", name)));
                    }
                    for ty in payload {
                        check_type(ty, layouts.len()).map_err(|e| wrong(&e))?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Check a whole file. Does nothing for a file without types: the VM checks its values as it runs.
pub fn verify(bytecode: &Bytecode) -> Result<(), String> {
    let Some(layouts) = &bytecode.layouts else {
        return Ok(());
    };
    check_layouts(bytecode, layouts)?;

    let program = Program::new(bytecode, layouts);
    let mut names = HashSet::new();
    for function in &bytecode.functions {
        let is_code = matches!(function.fn_type, FunctionType::Regular | FunctionType::Closure);
        if is_code != function.types.is_some() {
            return Err(format!("function '{}': has no types, or shouldn't have any", function.name));
        }
        if !names.insert(&function.name) {
            return Err(format!("function '{}': listed twice", function.name));
        }
    }
    let mut names = HashSet::new();
    for (name, object) in &bytecode.object_inits {
        if !names.insert(name) {
            return Err(format!("type '{}': listed twice", name));
        }
        let object = object.read().unwrap();
        let properties = object.properties.values().chain(object.indexed.iter().flatten());
        for property in properties {
            if let Value::Function(method) = &property.value {
                let method = method.read().unwrap();
                if !program.functions.contains_key(&method.name) {
                    return Err(format!("type '{}': method '{}' doesn't exist", name, method.name));
                }
            } else {
                constant_type(&property.value).map_err(|e| format!("type '{}': {}", name, e))?;
            }
        }
    }
    if let Some(Callee { types: Some(types) }) = program.functions.get("main") {
        // The VM starts it without any, so they would all be nil.
        if types.params.iter().any(|ty| *ty != Ty::Any) || types.this != Ty::Any {
            return Err("function 'main': can't take typed arguments".to_string());
        }
    }
    for function in &bytecode.functions {
        if let Some(types) = &function.types {
            check_function(&program, function, types)
                .map_err(|message| format!("function '{}': {}", function.name, message))?;
        }
    }
    Ok(())
}

/// The type of a field of a shared struct: a number or bool, or a shared struct for a struct
/// inside. `None` if there is no such field.
fn shared_field(program: &Program, id: u32, name: &str) -> Result<Option<Ty>, String> {
    use crate::lang::shared::{FieldKind, SharedShape};
    let shape = SharedShape::new(&program.layouts, id)?;
    Ok(shape.field(name).map(|field| match &field.kind {
        FieldKind::Word(ty) => ty.clone(),
        FieldKind::Struct(inner) => Ty::SharedStruct(inner.layout.id),
    }))
}

