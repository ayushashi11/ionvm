//! Native code must do what the interpreter does, and must never keep a worker to itself.
#![cfg(all(target_arch = "x86_64", target_os = "linux"))]

use std::sync::Arc;

use vmm::bytecode::instruction::{Bytecode, Instruction, OperandType};
use vmm::bytecode::opcode::Opcode;
use vmm::bytecode::types::{FnTypes, Layout, LayoutKind, Ty};
use vmm::lang::types::{Function, FunctionType, Object, Value};
use vmm::vm::IonVM;

fn r(register: usize) -> OperandType {
    OperandType::Register(register)
}

fn c(value: Value) -> OperandType {
    OperandType::Constant(value)
}

fn int(n: i64) -> OperandType {
    c(Value::Int(n))
}

fn off(offset: i64) -> OperandType {
    OperandType::Offset(offset)
}

fn named(name: &str) -> OperandType {
    OperandType::Function(name.to_string())
}

fn op(opcode: Opcode, operands: Vec<OperandType>) -> Instruction {
    Instruction::new(opcode, operands)
}

fn call(name: &str, args: Vec<OperandType>, dst: usize) -> Instruction {
    let mut operands = vec![named(name), off(args.len() as i64)];
    operands.extend(args);
    operands.push(r(dst));
    op(Opcode::Call, operands)
}

fn function(name: &str, params: &[Ty], ret: Ty, registers: &[Ty], code: Vec<Instruction>) -> Function {
    let mut function =
        Function::new(name.to_string(), code, registers.len(), params.len(), FunctionType::Regular);
    function.types = Some(Arc::new(FnTypes {
        params: params.to_vec(),
        ret,
        this: Ty::Any,
        registers: registers.to_vec(),
    }));
    function
}

/// A new register of type `any` for a function, with its index.
fn new_register(function: &mut Function) -> usize {
    let types = Arc::make_mut(function.types.as_mut().unwrap());
    types.registers.push(Ty::Any);
    function.register_count += 1;
    types.registers.len() - 1
}

/// Make a function stay in the interpreter, by using a type as a value at its start.
fn interpreted(mut function: Function) -> Function {
    let register = new_register(&mut function);
    let code = [
        op(Opcode::LoadConst, vec![OperandType::Property("Nothing".to_string()), r(register)]),
        op(Opcode::LoadConst, vec![r(register), r(register)]),
    ];
    function.instructions.splice(0..0, code);
    function
}

/// Send a message to the process itself and take it back, at the start of a function.
fn with_message(mut function: Function, message: i64) -> Function {
    let register = new_register(&mut function);
    let code = [
        op(Opcode::Send, vec![OperandType::SelfProc, int(message)]),
        op(Opcode::Receive, vec![r(register)]),
    ];
    function.instructions.splice(0..0, code);
    function
}

fn program(functions: Vec<Function>) -> Bytecode {
    Bytecode {
        functions,
        entry_point: "main".to_string(),
        native_declarations: vec![],
        // A type, so that `interpreted` can use it as a value.
        object_inits: vec![("Nothing".to_string(), Arc::new(std::sync::RwLock::new(Object::new(None))))],
        layouts: Some(vec![Arc::new(Layout { id: 0, name: "Nothing".to_string(), kind: LayoutKind::Struct(vec![]) })]),
    }
}

fn finish(mut vm: IonVM) -> Result<Value, String> {
    vm.run()?;
    Ok(vm.entrypoint_return().unwrap())
}

/// Run on both engines. They must agree, floats to the last bit (any NaN equals any other).
fn both(functions: Vec<Function>) -> Result<Value, String> {
    let interpreted = finish(IonVM::new(program(functions.clone())).unwrap());
    let vm = IonVM::new_native(program(functions.clone())).unwrap();
    let native_program = vm.scheduler.native.as_ref().unwrap();
    let skipped = native_program.skipped();
    let why = "uses a type as a value";
    assert!(skipped.iter().all(|(_, reason)| reason == why), "every other function should be native: {skipped:?}");
    let native = finish(vm);
    let same = match (&interpreted, &native) {
        (Ok(Value::Float(a)), Ok(Value::Float(b))) => a.to_bits() == b.to_bits() || a.is_nan() && b.is_nan(),
        (a, b) => a == b,
    };
    if !same {
        for function in &functions {
            eprintln!("{} {:?}", function.name, function.types);
            for (pc, inst) in function.instructions.iter().enumerate() {
                eprintln!("  {pc}: {inst:?}");
            }
        }
        panic!("interpreted {interpreted:?}, native {native:?}");
    }
    native
}

/// `main` returns `left <opcode> right`, with both sides in registers.
fn binary(opcode: Opcode, left: Value, right: Value, ret: Ty) -> Result<Value, String> {
    let ty = |value: &Value| match value {
        Value::Int(_) => Ty::Int,
        Value::Float(_) => Ty::Float,
        Value::Bool(_) => Ty::Bool,
        _ => Ty::Nil,
    };
    let registers = [ty(&left), ty(&right), ret.clone()];
    let code = vec![
        op(Opcode::LoadConst, vec![c(left), r(0)]),
        op(Opcode::LoadConst, vec![c(right), r(1)]),
        op(opcode, vec![r(0), r(1), r(2)]),
        op(Opcode::Ret, vec![r(2)]),
    ];
    both(vec![function("main", &[], ret, &registers, code)])
}

/// `count(n)` loops n times and returns n.
fn count() -> Function {
    let code = vec![
        op(Opcode::LoadConst, vec![int(0), r(0)]),
        op(Opcode::LoadConst, vec![OperandType::Argument(0), r(1)]),
        op(Opcode::Ge, vec![r(0), r(1), r(2)]),
        op(Opcode::JumpTrue, vec![r(2), off(3)]),
        op(Opcode::IAddRCR, vec![r(0), int(1), r(0)]),
        op(Opcode::Jump, vec![off(-3)]),
        op(Opcode::Ret, vec![r(0)]),
    ];
    function("count", &[Ty::Int], Ty::Int, &[Ty::Int, Ty::Int, Ty::Bool], code)
}

/// `depth(n)` calls itself n times without a loop.
fn depth() -> Function {
    let code = vec![
        op(Opcode::LoadConst, vec![OperandType::Argument(0), r(0)]),
        op(Opcode::IGtRCR, vec![r(0), int(0), r(1)]),
        op(Opcode::JumpTrue, vec![r(1), off(2)]),
        op(Opcode::Ret, vec![int(0)]),
        op(Opcode::ISubRCR, vec![r(0), int(1), r(0)]),
        call("depth", vec![r(0)], 2),
        op(Opcode::IAddRCR, vec![r(2), int(1), r(2)]),
        op(Opcode::Ret, vec![r(2)]),
    ];
    function("depth", &[Ty::Int], Ty::Int, &[Ty::Int, Ty::Bool, Ty::Int], code)
}

fn main_calling(name: &str, n: i64) -> Function {
    let code = vec![call(name, vec![int(n)], 0), op(Opcode::Ret, vec![r(0)])];
    function("main", &[], Ty::Int, &[Ty::Int], code)
}

#[test]
fn integers_wrap_and_zero_ends_the_process() {
    use Opcode::*;
    let run = |opcode, a, b| binary(opcode, Value::Int(a), Value::Int(b), Ty::Int);
    assert_eq!(run(Add, i64::MAX, 1), Ok(Value::Int(i64::MIN)));
    assert_eq!(run(Mul, i64::MAX, 2), Ok(Value::Int(-2)));
    assert_eq!(run(Div, -7, 2), Ok(Value::Int(-3)));
    assert_eq!(run(Rem, -7, 2), Ok(Value::Int(-1)));
    assert_eq!(run(Div, i64::MIN, -1), Ok(Value::Int(i64::MIN)));
    assert_eq!(run(Rem, i64::MIN, -1), Ok(Value::Int(0)));
    for opcode in [Div, Rem] {
        assert_eq!(run(opcode, 1, 0), Err("Process 0 error: in 'main': division by zero".to_string()));
    }
    for (opcode, a, b) in [
        (IDivRCR, r(0), int(0)),
        (IRemRCR, r(0), int(0)),
        (IDivCRR, int(5), r(0)),
        (IRemCRR, int(5), r(0)),
    ] {
        let code = vec![
            op(LoadConst, vec![int(0), r(0)]),
            op(opcode, vec![a, b, r(1)]),
            op(Ret, vec![r(1)]),
        ];
        let result = both(vec![function("main", &[], Ty::Int, &[Ty::Int, Ty::Int], code)]);
        assert!(result.unwrap_err().contains("division by zero"));
    }
}

#[test]
fn floats_follow_ieee() {
    use Opcode::*;
    let float = Value::Float;
    for opcode in [Div, FDivRRR] {
        assert_eq!(binary(opcode, float(1.0), float(0.0), Ty::Float), Ok(float(f64::INFINITY)));
        assert_eq!(binary(opcode, float(1.0), float(-0.0), Ty::Float), Ok(float(f64::NEG_INFINITY)));
        assert!(matches!(binary(opcode, float(0.0), float(0.0), Ty::Float), Ok(Value::Float(n)) if n.is_nan()));
    }
    for opcode in [Eq, Lt, Le, Gt, Ge] {
        assert_eq!(binary(opcode, float(f64::NAN), float(1.0), Ty::Bool), Ok(Value::Bool(false)));
    }
    assert_eq!(binary(Neq, float(f64::NAN), float(f64::NAN), Ty::Bool), Ok(Value::Bool(true)));
    assert_eq!(binary(Add, Value::Int(1), float(0.5), Ty::Float), Ok(float(1.5)));
    assert_eq!(binary(Eq, Value::Int(1), float(1.0), Ty::Bool), Ok(Value::Bool(false)));
}

#[test]
fn a_cast_and_a_trap_end_the_process() {
    for value in [Value::Nil, Value::Int(3), Value::Float(1.5), Value::Bool(true)] {
        let code = vec![
            op(Opcode::LoadConst, vec![c(value.clone()), r(0)]),
            op(Opcode::Cast, vec![r(0), OperandType::Type(Ty::Int), r(1)]),
            op(Opcode::Ret, vec![r(1)]),
        ];
        let result = both(vec![function("main", &[], Ty::Int, &[Ty::Any, Ty::Int], code)]);
        assert_eq!(result.is_ok(), value == Value::Int(3));
    }
    let code = vec![op(Opcode::Trap, vec![c(Value::String("no way on".to_string()))])];
    let result = both(vec![function("main", &[], Ty::Int, &[], code)]);
    assert_eq!(result, Err("Process 0 error: no way on".to_string()));
}

#[test]
fn a_long_loop_and_deep_recursion_yield_after_2000_reductions() {
    for (function, n) in [(count(), 1_000_000), (depth(), 50_000)] {
        let name = function.name.clone();
        let mut vm = IonVM::new_native(program(vec![function, main_calling(&name, n)])).unwrap();
        let mut turns = 0;
        while vm.step().unwrap() {
            turns += 1;
        }
        // One reduction for each round or call, and a few for `main`.
        assert_eq!(turns, n / 2_000 + 1, "{name}");
    }
}

#[test]
fn recursion_without_an_end_ends_only_its_process() {
    let code = vec![call("forever", vec![int(1)], 0), op(Opcode::Ret, vec![r(0)])];
    let forever = function("forever", &[Ty::Int], Ty::Int, &[Ty::Int], code);
    let vm = IonVM::new_native(program(vec![forever, count(), main_calling("count", 5_000_000)])).unwrap();
    for _ in 0..3 {
        vm.spawn_process("forever", vec![Value::Int(1)]).unwrap();
    }
    let scheduler = Arc::clone(&vm.scheduler);
    let error = finish(vm).unwrap_err();
    assert!(error.contains("in 'forever': out of stack"), "{error}");
    // The main process still finished.
    assert_eq!(scheduler.state.lock().unwrap().entrypoint_return, Some(Value::Int(5_000_000)));
}

#[test]
fn a_short_process_gets_its_turn_among_busy_ones() {
    let busy = 50_000_000;
    let mut vm = IonVM::new_native(program(vec![count(), main_calling("count", 1)])).unwrap();
    for _ in 0..8 {
        vm.spawn_process("count", vec![Value::Int(busy)]).unwrap();
    }
    vm.spawn_process("count", vec![Value::Int(1)]).unwrap();
    // One round of the queue is enough for `main` and the last process.
    for _ in 0..10 {
        assert!(vm.step().unwrap());
    }
    assert_eq!(vm.scheduler.state.lock().unwrap().active_processes, 8);
}

#[test]
fn many_processes_can_stop_halfway() {
    let vm = IonVM::new_native(program(vec![count(), depth(), main_calling("count", 1)])).unwrap();
    for i in 0..2_000 {
        let name = if i % 2 == 0 { "count" } else { "depth" };
        vm.spawn_process(name, vec![Value::Int(5_000)]).unwrap();
    }
    assert_eq!(finish(vm), Ok(Value::Int(1)));
}

#[test]
fn a_dropped_vm_frees_calls_that_stopped_halfway() {
    let mut vm = IonVM::new_native(program(vec![count(), main_calling("count", i64::MAX)])).unwrap();
    for _ in 0..3 {
        assert!(vm.step().unwrap());
    }
}

#[test]
fn an_interpreted_function_can_call_a_native_one() {
    let code = vec![
        op(Opcode::LoadConst, vec![c(Value::String("text".to_string())), r(1)]),
        call("count", vec![int(10_000)], 0),
        op(Opcode::BuildString, vec![r(0), r(1), r(1)]),
        op(Opcode::Ret, vec![r(1)]),
    ];
    let main = interpreted(function("main", &[], Ty::Text, &[Ty::Int, Ty::Text], code));
    let vm = IonVM::new_native(program(vec![count(), main])).unwrap();
    assert_eq!(vm.scheduler.native.as_ref().unwrap().native_count(), 1);
    assert_eq!(finish(vm), Ok(Value::String("10000text".to_string())));
}

#[test]
fn a_native_function_can_call_an_interpreted_one() {
    // `inbox` stays in the interpreter, sends and receives there, and calls native code itself.
    let code = vec![
        op(Opcode::Send, vec![OperandType::SelfProc, OperandType::Argument(0)]),
        op(Opcode::Receive, vec![r(0)]),
        op(Opcode::BuildString, vec![r(0), OperandType::Argument(1), r(1)]),
        call("count", vec![OperandType::Argument(0)], 2),
        op(Opcode::BuildString, vec![r(1), r(2), r(3)]),
        op(Opcode::Ret, vec![r(3)]),
    ];
    let inbox = function("inbox", &[Ty::Int, Ty::Text], Ty::Text, &[Ty::Any, Ty::Text, Ty::Int, Ty::Text], code);
    let inbox = interpreted(inbox);
    let code = vec![
        op(Opcode::LoadConst, vec![c(Value::String("a".to_string())), r(0)]),
        call("inbox", vec![int(3), r(0)], 0),
        call("inbox", vec![int(40), r(0)], 0),
        op(Opcode::Ret, vec![r(0)]),
    ];
    let main = function("main", &[], Ty::Text, &[Ty::Text], code);
    let functions = vec![count(), inbox, main];
    let interpreted = finish(IonVM::new(program(functions.clone())).unwrap());
    assert_eq!(interpreted, Ok(Value::String("403a340".to_string())));
    let vm = IonVM::new_native(program(functions.clone())).unwrap();
    let native = vm.scheduler.native.as_ref().unwrap();
    assert_eq!(native.skipped(), [("inbox".to_string(), "uses a type as a value".to_string())]);
    assert_eq!(native.native_count(), 2);
    assert_eq!(finish(vm), interpreted);

    // Many calls, so that native code yields and collects in between.
    let code = vec![
        op(Opcode::LoadConst, vec![c(Value::String("a".to_string())), r(0)]),
        op(Opcode::LoadConst, vec![int(0), r(1)]),
        op(Opcode::Ge, vec![r(1), int(500), r(2)]),
        op(Opcode::JumpTrue, vec![r(2), off(4)]),
        call("inbox", vec![r(1), r(0)], 0),
        op(Opcode::IAddRCR, vec![r(1), int(1), r(1)]),
        op(Opcode::Jump, vec![off(-4)]),
        op(Opcode::Ret, vec![r(0)]),
    ];
    let main = function("main", &[], Ty::Text, &[Ty::Text, Ty::Int, Ty::Bool], code);
    let functions = vec![functions[0].clone(), functions[1].clone(), main];
    let interpreted = finish(IonVM::new(program(functions.clone())).unwrap());
    assert!(matches!(&interpreted, Ok(Value::String(text)) if text.len() > 2000));
    for engine in [IonVM::new_native, IonVM::new_native_checked] {
        let vm = engine(program(functions.clone())).unwrap();
        assert_eq!(vm.scheduler.native.as_ref().unwrap().native_count(), 2);
        assert_eq!(finish(vm), interpreted);
    }
}

#[test]
fn native_code_spawns_sends_and_receives() {
    // Each worker counts to its number and sends the result to `main`, which adds them up.
    let code = vec![
        call("count", vec![OperandType::Argument(1)], 0),
        op(Opcode::Send, vec![OperandType::Argument(0), r(0)]),
        op(Opcode::Ret, vec![r(0)]),
    ];
    let worker = function("worker", &[Ty::Int, Ty::Int], Ty::Int, &[Ty::Int], code);
    let mut code = vec![op(Opcode::LoadConst, vec![int(0), r(0)])];
    for n in [100, 2_000, 30_000, 400_000] {
        code.push(op(Opcode::Spawn, vec![named("worker"), off(2), OperandType::SelfProc, int(n), r(1)]));
    }
    for _ in 0..4 {
        code.push(op(Opcode::Receive, vec![r(2)]));
        code.push(op(Opcode::Add, vec![r(0), r(2), r(0)]));
    }
    code.push(op(Opcode::Ret, vec![r(0)]));
    let main = function("main", &[], Ty::Any, &[Ty::Any, Ty::Int, Ty::Any], code);
    let functions = vec![count(), worker, main];
    let interpreted = finish(IonVM::new(program(functions.clone())).unwrap());
    assert_eq!(interpreted, Ok(Value::Int(432_100)));
    for engine in [IonVM::new_native, IonVM::new_native_checked] {
        let vm = engine(program(functions.clone())).unwrap();
        assert_eq!(vm.scheduler.native.as_ref().unwrap().skipped(), []);
        assert_eq!(finish(vm), interpreted);
    }
}

#[test]
fn a_message_from_native_code_is_a_copy() {
    // `main` sends an array to itself, changes it, and the message still has the old item.
    let array = c(Value::IntArray(Arc::new(std::sync::RwLock::new(vec![1, 2]))));
    let code = vec![
        op(Opcode::LoadConst, vec![array, r(0)]),
        op(Opcode::Send, vec![OperandType::SelfProc, r(0)]),
        op(Opcode::IArraySet, vec![r(0), int(0), int(9)]),
        op(Opcode::Receive, vec![r(1)]),
        op(Opcode::Ret, vec![r(1)]),
    ];
    let main = function("main", &[], Ty::Any, &[Ty::IntArray, Ty::Any], code);
    let functions = vec![main];
    let interpreted = finish(IonVM::new(program(functions.clone())).unwrap());
    let ints = |items: Vec<i64>| Value::IntArray(Arc::new(std::sync::RwLock::new(items)));
    assert_eq!(interpreted, Ok(ints(vec![1, 2])));
    let vm = IonVM::new_native(program(functions)).unwrap();
    assert_eq!(vm.scheduler.native.as_ref().unwrap().native_count(), 1);
    assert_eq!(finish(vm), interpreted);
}

#[test]
fn a_native_caller_stays_interpreted_if_a_copy_could_hide_a_change() {
    // `keep` could hold on to the array, so `main` can't give it a copy.
    let code = vec![op(Opcode::Send, vec![OperandType::SelfProc, int(1)]), op(Opcode::Ret, vec![int(0)])];
    let keep = interpreted(function("keep", &[Ty::IntArray], Ty::Int, &[], code));
    let code = vec![
        op(Opcode::LoadConst, vec![c(Value::IntArray(Arc::new(std::sync::RwLock::new(vec![1])))), r(0)]),
        call("keep", vec![r(0)], 1),
        op(Opcode::Ret, vec![r(1)]),
    ];
    let main = function("main", &[], Ty::Int, &[Ty::IntArray, Ty::Int], code);
    let vm = IonVM::new_native(program(vec![keep, main])).unwrap();
    let skipped = vm.scheduler.native.as_ref().unwrap().skipped().to_vec();
    assert!(skipped.contains(&("main".to_string(), "calls 'keep'".to_string())), "{skipped:?}");
    assert_eq!(finish(vm), Ok(Value::Int(0)));
}

#[test]
fn native_code_needs_a_file_with_types() {
    let mut bytecode = program(vec![count(), main_calling("count", 1)]);
    bytecode.layouts = None;
    for function in &mut bytecode.functions {
        function.types = None;
    }
    assert!(IonVM::new_native(bytecode).err().unwrap().contains("types"));
}

// ---- Random programs ----

/// A small random number generator (xorshift), so a failure can be repeated from its seed.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 8) as usize % n
    }

    fn pick<T: Clone>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())].clone()
    }

    fn constant(&mut self, ty: &Ty) -> Value {
        match ty {
            Ty::Int => Value::Int(self.pick(&[0, 1, -1, 2, 7, -13, 1 << 40, i64::MAX, i64::MIN])),
            Ty::Float => Value::Float(self.pick(&[0.0, -0.0, 1.0, -2.5, 1e300, 3.0, f64::INFINITY, f64::NAN])),
            Ty::Bool => Value::Bool(self.below(2) == 0),
            Ty::Nil => Value::Nil,
            _ => {
                let ty = self.scalar();
                self.constant(&ty)
            }
        }
    }

    fn scalar(&mut self) -> Ty {
        self.pick(&[Ty::Int, Ty::Int, Ty::Float, Ty::Bool, Ty::Nil])
    }
}

struct Writer<'a> {
    random: &'a mut Random,
    params: Vec<Ty>,
    ret: Ty,
    registers: Vec<Ty>,
    /// Registers that random code may write. The others count loops.
    free: usize,
    code: Vec<Instruction>,
    callees: &'a [Function],
}

impl Writer<'_> {
    /// Something of this type: a register, an argument or a constant.
    fn source(&mut self, ty: &Ty) -> OperandType {
        let registers: Vec<usize> = (0..self.registers.len()).filter(|i| self.registers[*i] == *ty).collect();
        let args: Vec<usize> = (0..self.params.len()).filter(|i| self.params[*i] == *ty).collect();
        match self.random.below(6) {
            0 if !args.is_empty() => OperandType::Argument(self.random.pick(&args)),
            1..=4 if !registers.is_empty() => r(self.random.pick(&registers)),
            _ if *ty == Ty::Any && !registers.is_empty() => r(self.random.pick(&registers)),
            _ => c(self.random.constant(ty)),
        }
    }

    /// A register that can take this type, if there is one.
    fn place(&mut self, ty: &Ty) -> Option<OperandType> {
        let places: Vec<usize> = (0..self.free).filter(|i| ty.flows_to(&self.registers[*i])).collect();
        (!places.is_empty()).then(|| r(self.random.pick(&places)))
    }

    fn statement(&mut self, nesting: usize) {
        use Opcode::*;
        match self.random.below(if nesting > 0 { 12 } else { 9 }) {
            0..=2 => {
                let opcode = self.random.pick(&[Add, Sub, Mul, Div, Rem]);
                let (left, right) = (self.random.scalar(), self.random.scalar());
                let result = match (&left, &right, opcode) {
                    (Ty::Int, Ty::Int, _) => Ty::Int,
                    (Ty::Float, Ty::Float, Rem) => Ty::Any,
                    (Ty::Float | Ty::Int, Ty::Float | Ty::Int, _) if opcode != Rem => Ty::Float,
                    _ => Ty::Any,
                };
                let operands = (self.source(&left), self.source(&right));
                if let Some(dst) = self.place(&result) {
                    self.code.push(op(opcode, vec![operands.0, operands.1, dst]));
                }
            }
            3 => {
                let (opcode, ty, result) = self.random.pick(&[
                    (IAddRRR, Ty::Int, Ty::Int),
                    (ISubRRR, Ty::Int, Ty::Int),
                    (IMulRRR, Ty::Int, Ty::Int),
                    (IEqRRR, Ty::Int, Ty::Bool),
                    (ILtRRR, Ty::Int, Ty::Bool),
                    (IGtRRR, Ty::Int, Ty::Bool),
                    (FAddRRR, Ty::Float, Ty::Float),
                    (FSubRRR, Ty::Float, Ty::Float),
                    (FMulRRR, Ty::Float, Ty::Float),
                    (FDivRRR, Ty::Float, Ty::Float),
                    (FEqRRR, Ty::Float, Ty::Bool),
                    (FLtRRR, Ty::Float, Ty::Bool),
                    (FGtRRR, Ty::Float, Ty::Bool),
                ]);
                let (left, right) = (self.source(&ty), self.source(&ty));
                let in_registers = matches!((&left, &right), (OperandType::Register(_), OperandType::Register(_)));
                if let (true, Some(dst)) = (in_registers, self.place(&result)) {
                    self.code.push(op(opcode, vec![left, right, dst]));
                }
            }
            4 => {
                let opcode = self.random.pick(&[Eq, Neq, Lt, Le, Gt, Ge]);
                let (mut left, mut right) = (self.random.scalar(), self.random.scalar());
                if matches!(opcode, Eq | Neq) {
                    left = self.random.pick(&[left, Ty::Any]);
                    right = self.random.pick(&[right, Ty::Any]);
                }
                let operands = (self.source(&left), self.source(&right));
                if let Some(dst) = self.place(&Ty::Bool) {
                    self.code.push(op(opcode, vec![operands.0, operands.1, dst]));
                }
            }
            5 => {
                let ty = self.random.pick(&[Ty::Bool, Ty::Int]);
                let operands = (self.source(&ty), self.source(&ty));
                if let Some(dst) = self.place(&ty) {
                    self.code.push(match self.random.below(3) {
                        0 => op(Not, vec![operands.0, dst]),
                        1 => op(And, vec![operands.0, operands.1, dst]),
                        _ => op(Or, vec![operands.0, operands.1, dst]),
                    });
                }
            }
            6 => {
                let ty = self.random.scalar();
                let value = self.source(&ty);
                if let Some(dst) = self.place(&ty) {
                    self.code.push(op(LoadConst, vec![value, dst]));
                }
            }
            7 => {
                // Usually preceded by a write, so that most casts pass.
                let ty = self.random.scalar();
                let value = self.source(&ty);
                let (Some(any), Some(dst)) = (self.place(&Ty::Any), self.place(&ty)) else { return };
                if self.random.below(8) > 0 {
                    self.code.push(op(LoadConst, vec![value, any.clone()]));
                }
                self.code.push(op(Cast, vec![any, OperandType::Type(ty), dst]));
            }
            8 => {
                if self.callees.is_empty() {
                    return;
                }
                let callee = &self.callees[self.random.below(self.callees.len())];
                let types = callee.types.clone().unwrap();
                let args = types.params.iter().map(|ty| self.source(ty)).collect();
                if let Some(OperandType::Register(dst)) = self.place(&types.ret) {
                    self.code.push(call(&callee.name, args, dst));
                }
            }
            9 | 10 => {
                let ty = self.random.pick(&[Ty::Bool, Ty::Bool, Ty::Int, Ty::Float, Ty::Nil, Ty::Any]);
                let condition = self.source(&ty);
                let jump = self.code.len();
                let opcode = self.random.pick(&[JumpTrue, JumpFalse]);
                self.code.push(op(Nop, vec![]));
                self.block(nesting - 1);
                let length = (self.code.len() - jump) as i64;
                self.code[jump] = op(opcode, vec![condition, off(length)]);
                // A jump needs something to land on.
                self.code.push(op(Nop, vec![]));
            }
            _ => {
                let counter = self.registers.len();
                self.registers.push(Ty::Int);
                let done = self.registers.len();
                // Hidden like a finished loop's registers, because the loop's end writes it.
                self.registers.push(Ty::Text);
                let rounds = self.random.below(12) as i64;
                self.code.push(op(LoadConst, vec![int(0), r(counter)]));
                let start = self.code.len() as i64;
                self.block(nesting - 1);
                self.code.push(op(IAddRCR, vec![r(counter), int(1), r(counter)]));
                self.code.push(op(IGtRCR, vec![r(counter), int(rounds), r(done)]));
                let back = start - self.code.len() as i64;
                self.code.push(op(JumpFalse, vec![r(done), off(back)]));
            }
        }
    }

    fn block(&mut self, nesting: usize) {
        for _ in 0..1 + self.random.below(6) {
            // Hide a loop's own registers from the code after it. Nothing else has type `Text`.
            let registers = self.registers.len();
            self.statement(nesting);
            self.registers[registers..].fill(Ty::Text);
        }
    }
}

fn random_function(random: &mut Random, name: &str, params: Vec<Ty>, callees: &[Function]) -> Function {
    let ret = random.scalar();
    let registers: Vec<Ty> = (0..3 + random.below(8))
        .map(|_| if random.below(4) == 0 { Ty::Any } else { random.scalar() })
        .collect();
    let free = registers.len();
    let mut writer = Writer { random, params, ret, registers, free, code: vec![], callees };
    for register in 0..free {
        let ty = writer.registers[register].clone();
        if ty != Ty::Any {
            let value = writer.random.constant(&ty);
            writer.code.push(op(Opcode::LoadConst, vec![c(value), r(register)]));
        }
    }
    for _ in 0..3 {
        writer.block(3);
    }
    let result = writer.source(&writer.ret.clone());
    writer.code.push(op(Opcode::Ret, vec![result]));
    // Give the hidden loop registers their real types.
    for inst in &writer.code {
        match (inst.opcode, inst.operands.last()) {
            (Opcode::IAddRCR, Some(OperandType::Register(i))) if *i >= free => writer.registers[*i] = Ty::Int,
            (Opcode::IGtRCR, Some(OperandType::Register(i))) if *i >= free => writer.registers[*i] = Ty::Bool,
            _ => {}
        }
    }
    function(name, &writer.params, writer.ret, &writer.registers, writer.code)
}

#[test]
fn random_programs_agree_on_both_engines() {
    let runs: u64 = std::env::var("RUNS").ok().and_then(|n| n.parse().ok()).unwrap_or(400);
    let first: u64 = std::env::var("SEED").ok().and_then(|n| n.parse().ok()).unwrap_or(1);
    let (mut finished, mut failed) = (0, 0);
    for seed in first..first + runs {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut functions = Vec::new();
        for i in 0..random.below(3) {
            let params = (0..random.below(9)).map(|_| random.scalar()).collect();
            let mut function = random_function(&mut random, &format!("f{i}"), params, &functions);
            if random.below(3) == 0 {
                // It stays in the interpreter, and native callers call it through the VM.
                function = interpreted(function);
            }
            if random.below(3) == 0 {
                function = with_message(function, i as i64);
            }
            functions.push(function);
        }
        let mut main = random_function(&mut random, "main", vec![], &functions);
        if random.below(4) == 0 {
            main = with_message(main, 7);
        }
        functions.push(main);
        let outcome = std::panic::catch_unwind(|| both(functions));
        match outcome {
            Ok(Ok(_)) => finished += 1,
            Ok(Err(_)) => failed += 1,
            Err(_) => panic!("seed {seed}"),
        }
    }
    eprintln!("{finished} finished, {failed} ended with an error");
    assert!(finished > runs / 4 && failed > 0);
}
