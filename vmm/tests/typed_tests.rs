//! Typed bytecode: the file format, what the load-time checker accepts and refuses, and the checks
//! that are left for run time.

use std::sync::{Arc, RwLock};

use vmm::bytecode::instruction::{Bytecode, Instruction, OperandType};
use vmm::bytecode::opcode::Opcode;
use vmm::bytecode::serde::{read_bytecode, write_bytecode};
use vmm::bytecode::types::{FnSig, FnTypes, Layout, LayoutKind, Ty};
use vmm::bytecode::verify::verify;
use vmm::lang::matcher::Pattern;
use vmm::lang::types::{Function, FunctionType, Object, Protection, Value};
use vmm::vm::IonVM;

use OperandType::{Argument, Offset, Register as R, RegisterList, This};

const POINT: Ty = Ty::Named(0);
const SHAPE: Ty = Ty::Named(1);

fn int(n: i64) -> OperandType {
    OperandType::Constant(Value::Int(n))
}

fn text(s: &str) -> OperandType {
    OperandType::Constant(Value::String(s.to_string()))
}

fn nil() -> OperandType {
    OperandType::Constant(Value::Nil)
}

fn prop(s: &str) -> OperandType {
    OperandType::Property(s.to_string())
}

fn named(s: &str) -> OperandType {
    OperandType::Function(s.to_string())
}

fn op(opcode: Opcode, operands: Vec<OperandType>) -> Instruction {
    Instruction::new(opcode, operands)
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

fn main_fn(ret: Ty, registers: &[Ty], code: Vec<Instruction>) -> Function {
    function("main", &[], ret, registers, code)
}

/// A program with `struct Point { x: int, tag: text }` and `enum Shape { dot, circle(int) }`.
fn program(functions: Vec<Function>) -> Bytecode {
    let type_object = |name: &str, method: Option<&str>| {
        let mut object = Object::new(None);
        object.set_property("@", Value::String(name.to_string()), Protection::Readonly);
        if let Some(method) = method {
            let method = Function::new(method.to_string(), vec![], 0, 0, FunctionType::Regular);
            object.set_property("get", Value::Function(Arc::new(RwLock::new(method))), Protection::Writeable);
        }
        (name.to_string(), Arc::new(RwLock::new(object)))
    };
    let has_method = functions.iter().any(|f| f.name == "Point.get");
    let fields = vec![("x".to_string(), Ty::Int), ("tag".to_string(), Ty::Text)];
    let variants = vec![("dot".to_string(), vec![]), ("circle".to_string(), vec![Ty::Int])];
    Bytecode {
        functions,
        entry_point: "main".to_string(),
        native_declarations: vec![],
        object_inits: vec![
            type_object("Point", has_method.then_some("Point.get")),
            type_object("Shape", None),
        ],
        layouts: Some(vec![
            Arc::new(Layout { id: 0, name: "Point".to_string(), kind: LayoutKind::Struct(fields) }),
            Arc::new(Layout { id: 1, name: "Shape".to_string(), kind: LayoutKind::Enum(variants) }),
        ]),
    }
}

fn run(bytecode: Bytecode) -> Result<Value, String> {
    let mut vm = IonVM::new(bytecode)?;
    vm.run()?;
    Ok(vm.entrypoint_return().unwrap())
}

#[track_caller]
fn refused(bytecode: Bytecode, why: &str) {
    let error = verify(&bytecode).expect_err("the checker must refuse this");
    assert!(error.contains(why), "refused for another reason: {error}");
    assert!(IonVM::new(bytecode).is_err(), "the VM must not start it either");
}

/// `main` with these registers and instructions, then `ret nil`.
#[track_caller]
fn refused_code(registers: &[Ty], mut code: Vec<Instruction>, why: &str) {
    code.push(op(Opcode::Ret, vec![nil()]));
    refused(program(vec![main_fn(Ty::Any, registers, code)]), why);
}

fn set(value: OperandType, register: usize) -> Instruction {
    op(Opcode::LoadConst, vec![value, R(register)])
}

fn new_point(x: usize, tag: usize, dst: usize) -> Instruction {
    op(Opcode::NewStruct, vec![prop("Point"), RegisterList(vec![x, tag]), R(dst)])
}

/// Uses a loop, a call, a struct, an enum, a match, a closure and a method.
fn sample() -> Bytecode {
    let double = function(
        "double",
        &[Ty::Int],
        Ty::Int,
        &[Ty::Int, Ty::Int],
        vec![
            set(Argument(0), 0),
            op(Opcode::IAddRRR, vec![R(0), R(0), R(1)]),
            op(Opcode::Ret, vec![R(1)]),
        ],
    );
    let mut get = function(
        "Point.get",
        &[],
        Ty::Int,
        &[POINT, Ty::Int],
        vec![
            set(This, 0),
            op(Opcode::GetProp, vec![R(0), prop("x"), R(1)]),
            op(Opcode::Ret, vec![R(1)]),
        ],
    );
    let types = Arc::make_mut(get.types.as_mut().unwrap());
    types.this = POINT;
    let mut add = function(
        "add",
        &[Ty::Int],
        Ty::Int,
        &[Ty::Any, Ty::Int, Ty::Int],
        vec![
            set(OperandType::Captured(0), 0),
            op(Opcode::Cast, vec![R(0), OperandType::Type(Ty::Int), R(1)]),
            set(Argument(0), 2),
            op(Opcode::IAddRRR, vec![R(1), R(2), R(2)]),
            op(Opcode::Ret, vec![R(2)]),
        ],
    );
    add.fn_type = FunctionType::Closure;
    let adder = Ty::Fn(Arc::new(FnSig { params: vec![Ty::Int], ret: Ty::Int }));
    let circle = Pattern::Object(vec![
        ("@@".to_string(), Pattern::Literal(Value::String("circle".to_string()))),
        ("@payload_0".to_string(), Pattern::Bind(6)),
    ]);
    let main = main_fn(
        Ty::Int,
        &[Ty::Int, Ty::Bool, Ty::Text, POINT, SHAPE, Ty::Any, Ty::Int, Ty::Array, adder],
        vec![
            set(int(1), 0),
            // while r0 < 10: r0 = double(r0)
            op(Opcode::ILtRCR, vec![R(0), int(10), R(1)]),
            op(Opcode::JumpFalse, vec![R(1), Offset(3)]),
            op(Opcode::Call, vec![named("double"), Offset(1), R(0), R(0)]),
            op(Opcode::Jump, vec![Offset(-3)]),
            // r0 = 16
            set(text("p"), 2),
            new_point(0, 2, 3),
            op(Opcode::GetProp, vec![R(3), prop("get"), R(5)]),
            op(Opcode::Call, vec![R(5), Offset(0), R(5)]),
            op(Opcode::Cast, vec![R(5), OperandType::Type(Ty::Int), R(0)]),
            op(Opcode::EMakeEnum, vec![text("Shape"), text("circle"), RegisterList(vec![0]), R(4)]),
            op(Opcode::Match, vec![R(4), Offset(1), OperandType::Pattern(circle), Offset(2), Offset(1)]),
            op(Opcode::Trap, vec![text("no arm")]),
            op(Opcode::MakeEnv, vec![R(7), RegisterList(vec![6])]),
            op(Opcode::MakeClosure, vec![named("add"), R(7), R(8)]),
            // 16 + 5
            op(Opcode::Call, vec![R(8), Offset(1), int(5), R(6)]),
            op(Opcode::Ret, vec![R(6)]),
        ],
    );
    program(vec![main, double, get, add])
}

#[test]
fn a_typed_program_loads_and_runs() {
    assert_eq!(verify(&sample()), Ok(()));
    assert_eq!(run(sample()), Ok(Value::Int(21)));
}

#[test]
fn a_typed_file_round_trips() {
    let mut bytes = Vec::new();
    write_bytecode(&mut bytes, &sample()).unwrap();
    let read = read_bytecode(&mut bytes.as_slice()).unwrap();
    assert_eq!(read.layouts, sample().layouts);
    for (read, written) in read.functions.iter().zip(&sample().functions) {
        assert_eq!(read, written);
    }
    assert_eq!(run(read), Ok(Value::Int(21)));
}

#[test]
fn a_file_without_types_still_runs_unchecked() {
    let code = vec![
        op(Opcode::IAddRRR, vec![R(0), R(1), R(2)]),
        op(Opcode::Ret, vec![R(2)]),
    ];
    let bytecode = Bytecode {
        functions: vec![Function::new("main".to_string(), code, 3, 0, FunctionType::Regular)],
        entry_point: "main".to_string(),
        native_declarations: vec![],
        object_inits: vec![],
        layouts: None,
    };
    let mut bytes = Vec::new();
    write_bytecode(&mut bytes, &bytecode).unwrap();
    // Old files start with the function count.
    assert_eq!(bytes[..8], 1u64.to_le_bytes());
    let read = read_bytecode(&mut bytes.as_slice()).unwrap();
    assert_eq!(read, bytecode);
    assert_eq!(run(read), Ok(Value::Int(0)));
}

#[test]
fn another_format_version_is_refused() {
    let mut bytes = Vec::new();
    write_bytecode(&mut bytes, &sample()).unwrap();
    bytes[8] = 99;
    let error = read_bytecode(&mut bytes.as_slice()).unwrap_err().to_string();
    assert!(error.contains("version 99"), "{error}");
}

/// Damage every byte of a file in three ways. Reading and checking may refuse it or not, but must
/// not crash, and must refuse it whenever the file is cut short.
#[test]
fn damaged_files_never_crash_the_loader() {
    let mut bytes = Vec::new();
    write_bytecode(&mut bytes, &sample()).unwrap();
    for i in 0..bytes.len() {
        for change in [1, 0x80, 0xff] {
            let mut damaged = bytes.clone();
            damaged[i] ^= change;
            if let Ok(bytecode) = read_bytecode(&mut damaged.as_slice()) {
                let _ = verify(&bytecode);
            }
        }
        assert!(read_bytecode(&mut &bytes[..i]).is_err(), "cut at {i}");
    }
}

#[test]
fn a_huge_register_count_is_refused() {
    for typed in [true, false] {
        let mut bytecode = sample();
        if !typed {
            bytecode.layouts = None;
        }
        let mut native = Function::new("sleep".to_string(), vec![], 0, 1, FunctionType::Native);
        native.register_count = 1 << 40;
        bytecode.functions.push(native);
        let mut file = Vec::new();
        write_bytecode(&mut file, &bytecode).unwrap();
        assert!(read_bytecode(&mut file.as_slice()).unwrap_err().to_string().contains("the limit is"));
    }
}

#[test]
fn deeply_nested_files_are_refused() {
    let mut value = Value::Nil;
    for _ in 0..1000 {
        value = Value::Array(Arc::new(RwLock::new(vec![value])));
    }
    let code = vec![op(Opcode::Ret, vec![OperandType::Constant(value)])];
    let mut bytes = Vec::new();
    write_bytecode(&mut bytes, &program(vec![main_fn(Ty::Any, &[], code)])).unwrap();
    assert!(read_bytecode(&mut bytes.as_slice()).is_err());
}

// ---- what the checker refuses ----

#[test]
fn refuses_a_wrong_operand_type() {
    refused_code(
        &[Ty::Text, Ty::Int],
        vec![set(text("a"), 0), op(Opcode::IAddRRR, vec![R(0), R(0), R(1)])],
        "r0 is text, but int is needed",
    );
    // An `any` needs a cast first.
    refused_code(&[Ty::Any, Ty::Int], vec![op(Opcode::IAddRRR, vec![R(0), R(0), R(1)])], "r0 is any");
    refused_code(&[Ty::Int], vec![op(Opcode::IAddRCR, vec![R(0), text("a"), R(0)])], "operand 1 is text");
}

#[test]
fn refuses_a_wrong_result_type() {
    refused_code(&[Ty::Int], vec![set(text("a"), 0)], "writes text to r0, which is int");
    // Adding an int to a bool can give nil, so the result isn't an int until it is checked.
    let bool = OperandType::Constant(Value::Bool(true));
    refused_code(
        &[Ty::Int],
        vec![set(int(1), 0), op(Opcode::Add, vec![R(0), bool, R(0)])],
        "writes any to r0",
    );
}

#[test]
fn refuses_registers_that_dont_exist() {
    refused_code(&[Ty::Any], vec![set(int(1), 1)], "register r1 doesn't exist");
    refused_code(&[Ty::Any], vec![op(Opcode::MakeEnv, vec![R(0), RegisterList(vec![9])])], "r9 doesn't exist");
    let bind = OperandType::Pattern(Pattern::Bind(7));
    refused_code(
        &[Ty::Any],
        vec![op(Opcode::Match, vec![R(0), Offset(1), bind, Offset(1), Offset(1)])],
        "r7 doesn't exist",
    );
    refused_code(&[Ty::Any], vec![set(Argument(0), 0)], "argument 0 doesn't exist");
}

#[test]
fn refuses_a_read_before_a_write() {
    refused_code(&[Ty::Int], vec![op(Opcode::IAddRCR, vec![R(0), int(1), R(0)])], "read before it is written");
    // Written on one path only.
    refused_code(
        &[Ty::Int, Ty::Any],
        vec![
            op(Opcode::JumpTrue, vec![R(1), Offset(2)]),
            set(int(1), 0),
            op(Opcode::IAddRCR, vec![R(0), int(1), R(0)]),
        ],
        "read before it is written",
    );
    // A loop that comes back with less written than the first time round.
    refused_code(
        &[Ty::Int, Ty::Any],
        vec![
            op(Opcode::Jump, vec![Offset(3)]),
            set(int(1), 0),
            op(Opcode::Jump, vec![Offset(1)]),
            op(Opcode::IAddRCR, vec![R(0), int(1), R(0)]),
            op(Opcode::JumpTrue, vec![R(1), Offset(-3)]),
        ],
        "read before it is written",
    );
    // An arm's bindings aren't written when another arm is taken.
    let arm = OperandType::Pattern(Pattern::Bind(0));
    refused_code(
        &[Ty::Int],
        vec![
            op(Opcode::Match, vec![int(1), Offset(1), arm, Offset(2), Offset(1)]),
            op(Opcode::Nop, vec![]),
            op(Opcode::IAddRCR, vec![R(0), int(1), R(0)]),
        ],
        "read before it is written",
    );
}

#[test]
fn refuses_bad_jumps() {
    for offset in [-1, 2, 3, i64::MAX, i64::MIN] {
        refused_code(&[], vec![op(Opcode::Jump, vec![Offset(offset)])], "jumps out of the function");
    }
    refused(program(vec![main_fn(Ty::Any, &[], vec![])]), "runs off the end");
    refused(program(vec![main_fn(Ty::Any, &[], vec![op(Opcode::Nop, vec![])])]), "runs off the end");
    // Without a default, the VM would take the arm count for an offset.
    let arm = OperandType::Pattern(Pattern::Wildcard);
    refused_code(&[], vec![op(Opcode::Match, vec![int(1), Offset(1), arm, Offset(1)])], "arm count");
}

#[test]
fn refuses_bad_calls() {
    let with_helper = |params: &[Ty], call: Vec<OperandType>, spawn: bool| {
        let helper = function("helper", params, Ty::Int, &[], vec![op(Opcode::Ret, vec![int(1)])]);
        let opcode = if spawn { Opcode::Spawn } else { Opcode::Call };
        let code = vec![op(opcode, call), op(Opcode::Ret, vec![nil()])];
        program(vec![main_fn(Ty::Any, &[Ty::Any], code), helper])
    };
    for spawn in [false, true] {
        let call = vec![named("helper"), Offset(0), R(0)];
        refused(with_helper(&[Ty::Int], call, spawn), "takes 1 argument(s), got 0");
        let call = vec![named("helper"), Offset(1), text("a"), R(0)];
        refused(with_helper(&[Ty::Int], call, spawn), "operand 2 is text");
        let call = vec![named("nobody"), Offset(0), R(0)];
        refused(with_helper(&[], call, spawn), "'nobody' doesn't exist");
        for count in [-1, 5, i64::MAX] {
            let call = vec![named("helper"), Offset(count), R(0)];
            refused(with_helper(&[], call, spawn), "argument count");
        }
    }
    // A method can't be called without its object.
    let mut bytecode = sample();
    bytecode.functions[0].instructions[0] = op(Opcode::Call, vec![named("Point.get"), Offset(0), R(0)]);
    refused(bytecode, "is a method");
}

#[test]
fn refuses_bad_structs_and_enums() {
    let registers = [Ty::Int, Ty::Text, POINT, SHAPE, Ty::Any];
    let bad = |inst: Instruction, why: &str| {
        refused_code(&registers, vec![set(int(1), 0), set(text("t"), 1), new_point(0, 1, 2), inst], why);
    };
    bad(new_point(1, 0, 2), "r1 is text, but int is needed");
    bad(op(Opcode::NewStruct, vec![prop("Point"), RegisterList(vec![0]), R(2)]), "needs 2 value(s)");
    bad(op(Opcode::NewStruct, vec![prop("Shape"), RegisterList(vec![]), R(3)]), "isn't a struct");
    bad(op(Opcode::NewStruct, vec![prop("Nope"), RegisterList(vec![]), R(4)]), "doesn't exist");
    // Making it field by field would leave it with nil fields for a while.
    bad(op(Opcode::NewObject, vec![R(4), prop("Point")]), "needs 1 operand(s)");
    bad(op(Opcode::SetProp, vec![R(2), prop("x"), text("a")]), "operand 2 is text");
    bad(op(Opcode::SetProp, vec![R(4), prop("@"), text("Point")]), "can't be changed");
    bad(op(Opcode::GetProp, vec![R(2), prop("x"), R(1)]), "writes int to r1");
    let shape = |variant: &str, payload: Vec<usize>| {
        op(Opcode::EMakeEnum, vec![text("Shape"), text(variant), RegisterList(payload), R(3)])
    };
    bad(shape("square", vec![]), "no variant 'square'");
    bad(shape("circle", vec![]), "needs 1 value(s)");
    bad(shape("circle", vec![1]), "r1 is text");
}

#[test]
fn refuses_a_wrong_return() {
    let ret = |operands| program(vec![main_fn(Ty::Int, &[], vec![op(Opcode::Ret, operands)])]);
    refused(ret(vec![text("a")]), "operand 0 is text");
    refused(ret(vec![]), "returns nil");
}

#[test]
fn refuses_instructions_and_operands_outside_the_typed_set() {
    refused_code(&[Ty::Any], vec![op(Opcode::Swap, vec![R(0), R(0)])], "isn't allowed in typed code");
    refused_code(&[Ty::Any], vec![op(Opcode::CallJit, vec![Offset(0), Offset(0), R(0)])], "isn't allowed");
    refused_code(&[Ty::Any], vec![set(OperandType::Captured(0), 0)], "must be a value");
    let object = Value::Object(Arc::new(RwLock::new(Object::new(None))));
    refused_code(&[Ty::Any], vec![set(OperandType::Constant(object), 0)], "constant isn't allowed");
    refused_code(&[Ty::Any], vec![op(Opcode::Add, vec![R(0)])], "needs 3 operand(s)");
}

#[test]
fn refuses_a_bad_type_section() {
    let broken = |change: &dyn Fn(&mut Bytecode), why: &str| {
        let mut bytecode = sample();
        change(&mut bytecode);
        refused(bytecode, why);
    };
    fn types(bytecode: &mut Bytecode, function: usize) -> &mut FnTypes {
        Arc::make_mut(bytecode.functions[function].types.as_mut().unwrap())
    }
    broken(&|b| b.functions[1].types = None, "has no types");
    broken(&|b| b.functions[2].name = "double".to_string(), "listed twice");
    broken(&|b| types(b, 0).registers.clear(), "register count");
    broken(&|b| b.functions[1].argument_count = 0, "argument count");
    broken(&|b| types(b, 0).registers[0] = Ty::Named(7), "type#7 doesn't exist");
    broken(&|b| types(b, 0).this = POINT, "'main'");
    broken(&|b| b.object_inits.truncate(1), "has no method table");
    broken(&|b| b.layouts.as_mut().unwrap().swap(0, 1), "listed twice");
    broken(
        &|b| {
            let method = Function::new("gone".to_string(), vec![], 0, 0, FunctionType::Regular);
            let method = Value::Function(Arc::new(RwLock::new(method)));
            b.object_inits[0].1.write().unwrap().set_property("get", method, Protection::Writeable);
        },
        "method 'gone' doesn't exist",
    );
}

// ---- what is left for run time ----

/// Run `main`, which has `any` registers r0 to r3, a point in r4 and a function value in r5.
fn run_any(code: Vec<Instruction>) -> Result<Value, String> {
    let mut start = vec![set(int(1), 6), set(text("t"), 7), new_point(6, 7, 4), set(named("double"), 5)];
    start.extend(code);
    let mut registers = vec![Ty::Any; 6];
    registers.extend([Ty::Int, Ty::Text]);
    let mut bytecode = sample();
    bytecode.functions[0] = main_fn(Ty::Any, &registers, start);
    run(bytecode)
}

fn ret(register: usize) -> Instruction {
    op(Opcode::Ret, vec![R(register)])
}

#[test]
fn a_cast_checks_the_value() {
    let cast = |value: OperandType, ty: Ty| {
        run_any(vec![set(value, 0), op(Opcode::Cast, vec![R(0), OperandType::Type(ty), R(1)]), ret(1)])
    };
    assert_eq!(cast(int(3), Ty::Int), Ok(Value::Int(3)));
    assert!(cast(nil(), Ty::Int).unwrap_err().contains("expected int, got nil"));
    assert!(cast(int(3), Ty::Float).is_err());
    assert!(cast(R(4), POINT).is_ok());
    assert!(cast(R(4), SHAPE).unwrap_err().contains("expected Shape, got Point"));
    // The type object isn't an instance, though it has the same tag.
    assert!(run_any(vec![set(prop("Point"), 0), op(Opcode::Cast, vec![R(0), OperandType::Type(POINT), R(1)]), ret(1)]).is_err());
}

#[test]
fn a_call_through_a_value_checks_its_arguments() {
    let call = |args: Vec<OperandType>| {
        let mut operands = vec![R(5), Offset(args.len() as i64)];
        operands.extend(args);
        operands.push(R(0));
        run_any(vec![op(Opcode::Call, operands), ret(0)])
    };
    assert_eq!(call(vec![int(4)]), Ok(Value::Int(8)));
    assert!(call(vec![text("a")]).unwrap_err().contains("argument 1 of 'double' must be int, got text"));
    assert!(call(vec![]).unwrap_err().contains("takes 1 argument(s), got 0"));
    assert!(run_any(vec![op(Opcode::Spawn, vec![R(5), Offset(1), text("a"), R(0)]), ret(0)]).is_err());
    // Taken from the type, a method has no point to work on.
    let from_type = vec![
        set(prop("Point"), 0),
        op(Opcode::GetProp, vec![R(0), prop("get"), R(1)]),
        op(Opcode::Call, vec![R(1), Offset(0), R(2)]),
        ret(2),
    ];
    assert!(run_any(from_type).unwrap_err().contains("without the object it belongs to"));
}

#[test]
fn a_field_keeps_its_type() {
    let store = |name: &str, value: OperandType| {
        run_any(vec![
            op(Opcode::SetProp, vec![R(4), prop(name), value]),
            op(Opcode::GetProp, vec![R(4), prop(name), R(0)]),
            ret(0),
        ])
    };
    assert_eq!(store("x", int(9)), Ok(Value::Int(9)));
    assert!(store("x", text("a")).unwrap_err().contains("field 'x' of 'Point' must be int, got text"));
    // The value can be the object itself.
    assert!(store("x", R(4)).is_err());
    // Fields are fixed once a program has loaded.
    assert!(store("extra", int(2)).unwrap_err().contains("'Point' has no field 'extra'"));
}

#[test]
fn types_are_locked_once_loaded() {
    let error = run_any(vec![set(prop("Point"), 0), op(Opcode::SetProp, vec![R(0), prop("get"), R(5)]), ret(0)])
        .unwrap_err();
    assert!(error.contains("can't change 'get' of a type"), "{error}");
}

#[test]
fn a_trap_ends_the_process() {
    let error = run_any(vec![op(Opcode::Trap, vec![text("stop here")])]).unwrap_err();
    assert!(error.contains("stop here"), "{error}");
}
