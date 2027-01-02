//! Memory: values that processes copy and share, and native code with its own heap. Native code must
//! do what the interpreter does, also when a collection moves everything at every allocation.
#![cfg(all(target_arch = "x86_64", target_os = "linux"))]

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use vmm::bytecode::instruction::{Bytecode, Instruction, OperandType};
use vmm::bytecode::opcode::Opcode;
use vmm::bytecode::types::{FnSig, FnTypes, Layout, LayoutKind, Ty};
use vmm::lang::matcher::Pattern;
use vmm::lang::types::{Function, FunctionType, Object, Protection, Value};
use vmm::vm::IonVM;

use OperandType::{Argument, Captured, Offset, Register as R, RegisterList, This};

const PAIR: Ty = Ty::Named(0);
const TREE: Ty = Ty::Named(1);
const OPTION: &str = "__ionvm.prelude.Option";
const RESULT: &str = "__ionvm.prelude.Result";

fn c(value: Value) -> OperandType {
    OperandType::Constant(value)
}

fn int(n: i64) -> OperandType {
    c(Value::Int(n))
}

fn text(s: &str) -> OperandType {
    c(Value::String(s.to_string()))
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

fn set(value: OperandType, register: usize) -> Instruction {
    op(Opcode::LoadConst, vec![value, R(register)])
}

fn call(callee: OperandType, args: Vec<OperandType>, dst: usize) -> Instruction {
    let mut operands = vec![callee, Offset(args.len() as i64)];
    operands.extend(args);
    operands.push(R(dst));
    op(Opcode::Call, operands)
}

fn ints(items: &[i64]) -> Value {
    Value::IntArray(Arc::new(RwLock::new(items.to_vec())))
}

fn floats(items: &[f64]) -> Value {
    Value::FloatArray(Arc::new(RwLock::new(items.to_vec())))
}

fn array(items: Vec<Value>) -> Value {
    Value::Array(Arc::new(RwLock::new(items)))
}

fn function(name: &str, this: Ty, params: &[Ty], ret: Ty, registers: &[Ty], code: Vec<Instruction>) -> Function {
    let kind = if name == "closure" { FunctionType::Closure } else { FunctionType::Regular };
    let mut function = Function::new(name.to_string(), code, registers.len(), params.len(), kind);
    let types = FnTypes { params: params.to_vec(), ret, this, registers: registers.to_vec() };
    function.types = Some(Arc::new(types));
    function
}

fn builtin(name: &str) -> Function {
    Function::new(name.to_string(), vec![], 0, 0, FunctionType::Native)
}

fn main_fn(registers: &[Ty], mut code: Vec<Instruction>, ret: usize) -> Function {
    code.push(op(Opcode::Ret, vec![R(ret)]));
    function("main", Ty::Any, &[], Ty::Any, registers, code)
}

/// `closure(n)` adds n to the first captured value and returns it.
fn helpers() -> Vec<Function> {
    use Opcode::*;
    vec![
        function("closure", Ty::Any, &[Ty::Any], Ty::Any, &[Ty::Any], vec![
            op(Add, vec![Captured(0), Argument(0), R(0)]),
            op(LoadConst, vec![R(0), Captured(0)]),
            op(LoadConst, vec![Captured(1), R(0)]),
            op(MakeEnv, vec![R(0), RegisterList(vec![0])]),
            op(LoadConst, vec![R(0), Captured(1)]),
            op(Ret, vec![Captured(0)]),
        ]),
        function("double", Ty::Any, &[Ty::Int], Ty::Int, &[Ty::Int], vec![
            op(Add, vec![Argument(0), Argument(0), R(0)]),
            op(Ret, vec![R(0)]),
        ]),
        // Changes the object it belongs to.
        function("Pair.bump", PAIR, &[Ty::Int], Ty::Text, &[Ty::Int, Ty::Text], vec![
            op(GetProp, vec![This, prop("n"), R(0)]),
            op(Add, vec![R(0), Argument(0), R(0)]),
            op(SetProp, vec![This, prop("n"), R(0)]),
            op(BuildString, vec![text("n is "), R(0), R(1)]),
            op(Ret, vec![R(1)]),
        ]),
        builtin("str_split"),
        builtin("str_trim"),
        builtin("len"),
    ]
}

/// A program with `struct Pair { n: int, any, name: text, list: [any] }`,
/// `enum Tree { leaf, one(int), two(any, text), pair(Pair) }` and an option.
fn program(mut functions: Vec<Function>) -> Bytecode {
    functions.extend(helpers());
    let type_object = |name: &str, method: Option<(&str, &str)>| {
        let mut object = Object::new(None);
        object.set_property("@", Value::String(name.to_string()), Protection::Readonly);
        if let Some((name, function)) = method {
            let method = Function::new(function.to_string(), vec![], 0, 0, FunctionType::Regular);
            object.set_property(name, Value::Function(Arc::new(RwLock::new(method))), Protection::Writeable);
        }
        (name.to_string(), Arc::new(RwLock::new(object)))
    };
    let field = |name: &str, ty| (name.to_string(), ty);
    let layout = |id, name: &str, kind| Arc::new(Layout { id, name: name.to_string(), kind });
    Bytecode {
        functions,
        entry_point: "main".to_string(),
        native_declarations: vec![],
        object_inits: vec![
            type_object("Pair", Some(("bump", "Pair.bump"))),
            type_object("Tree", None),
            type_object(OPTION, None),
            type_object(RESULT, None),
        ],
        layouts: Some(vec![
            layout(0, "Pair", LayoutKind::Struct(vec![
                field("n", Ty::Int),
                field("any", Ty::Any),
                field("name", Ty::Text),
                field("list", Ty::Array),
            ])),
            layout(1, "Tree", LayoutKind::Enum(vec![
                ("leaf".to_string(), vec![]),
                ("one".to_string(), vec![Ty::Int]),
                ("two".to_string(), vec![Ty::Any, Ty::Text]),
                ("pair".to_string(), vec![PAIR]),
            ])),
            layout(2, OPTION, LayoutKind::Enum(vec![
                ("none".to_string(), vec![]),
                ("some".to_string(), vec![Ty::Any]),
            ])),
            layout(3, RESULT, LayoutKind::Enum(vec![
                ("ok".to_string(), vec![Ty::Any]),
                ("err".to_string(), vec![Ty::Any]),
            ])),
        ]),
    }
}

fn finish(mut vm: IonVM) -> Result<Value, String> {
    vm.run()?;
    Ok(vm.entrypoint_return().unwrap())
}

/// Write a value down with everything in it. An object met before is written as its number, so this
/// also shows what is the same object and what is a copy.
fn show(value: &Value) -> String {
    fn go(value: &Value, seen: &mut HashMap<usize, usize>, out: &mut String) {
        let address = match value {
            Value::Array(items) => Arc::as_ptr(items) as usize,
            Value::IntArray(items) => Arc::as_ptr(items) as usize,
            Value::FloatArray(items) => Arc::as_ptr(items) as usize,
            Value::Object(object) => Arc::as_ptr(object) as usize,
            Value::Function(function) => Arc::as_ptr(function) as usize,
            Value::Float(n) => {
                out.push_str(&if n.is_nan() { "nan".to_string() } else { format!("{:?}", n) });
                return;
            }
            Value::SharedInts(items) => {
                out.push_str(&format!("shared{:?}", (0..items.len()).map(|i| items.load(i) as i64).collect::<Vec<_>>()));
                return;
            }
            value => {
                out.push_str(&format!("{:?}", value));
                return;
            }
        };
        let number = seen.len();
        if let Some(number) = seen.get(&address) {
            out.push_str(&format!("#{}", number));
            return;
        }
        seen.insert(address, number);
        match value {
            Value::Array(items) => {
                out.push('[');
                for item in items.read().unwrap().iter() {
                    go(item, seen, out);
                    out.push(',');
                }
                out.push(']');
            }
            Value::Object(object) => {
                let object = object.read().unwrap();
                out.push_str(object.layout.as_ref().map_or("record", |layout| &layout.name));
                let mut fields: Vec<_> = object.properties.iter().collect();
                fields.sort_by_key(|(name, _)| *name);
                for (name, property) in fields {
                    out.push_str(&format!(" {}=", name));
                    go(&property.value, seen, out);
                }
                out.push(';');
            }
            Value::Function(function) => {
                let function = function.read().unwrap();
                out.push_str(&format!("{} {:?}", function.name, function.fn_type));
                for part in [function.bound_this.clone(), function.closure_env.clone().map(Value::Array)] {
                    go(&part.unwrap_or(Value::Nil), seen, out);
                }
            }
            value => out.push_str(&format!("{:?}", value)),
        }
    }
    let mut out = String::new();
    go(value, &mut HashMap::new(), &mut out);
    out
}

/// Run on the interpreter, as native code, and as native code in checking mode. All must agree.
fn all(functions: Vec<Function>) -> Result<Value, String> {
    let run = |vm: Result<IonVM, String>| {
        let vm = vm.unwrap();
        if let Some(native) = &vm.scheduler.native {
            let skipped: Vec<_> = native.skipped().iter().filter(|(_, reason)| reason != "is built in").collect();
            assert!(skipped.is_empty(), "every function here should be native: {skipped:?}");
        }
        finish(vm)
    };
    let interpreted = run(IonVM::new(program(functions.clone())));
    for engine in [IonVM::new_native, IonVM::new_native_checked] {
        let native = run(engine(program(functions.clone())));
        let [a, b] = [&interpreted, &native].map(|result| result.as_ref().map(show));
        if a != b {
            for (pc, inst) in functions[0].instructions.iter().enumerate() {
                eprintln!("  {pc}: {inst:?}");
            }
            panic!("\ninterpreted {a:?}\nnative      {b:?}");
        }
    }
    interpreted
}

fn shown(functions: Vec<Function>) -> Result<String, String> {
    all(functions).map(|value| show(&value))
}

#[test]
fn an_index_must_be_inside_the_array() {
    let read = |array: Value, index: i64| {
        let ty = if matches!(array, Value::Array(_)) { Ty::Array } else { Ty::IntArray };
        let code = vec![set(c(array), 0), op(Opcode::GetIndex, vec![R(0), int(index), R(1)])];
        shown(vec![main_fn(&[ty, Ty::Any], code, 1)])
    };
    assert_eq!(read(ints(&[5, 6]), 1), Ok("Int(6)".to_string()));
    for index in [-1, 2, i64::MIN, i64::MAX] {
        let error = format!("in 'main': index {} is outside an array of length 2", index);
        assert!(read(ints(&[5, 6]), index).unwrap_err().contains(&error));
        assert!(read(array(vec![Value::Nil, Value::Nil]), index).unwrap_err().contains(&error));
    }
    let write = |index: OperandType, item: OperandType| {
        let code = vec![set(c(ints(&[5, 6])), 0), op(Opcode::ArraySet, vec![R(0), index, item])];
        shown(vec![main_fn(&[Ty::IntArray], code, 0)])
    };
    assert_eq!(write(int(0), int(9)), Ok("IntArray(RwLock { data: [9, 6], poisoned: false, .. })".to_string()));
    assert!(write(int(2), int(9)).unwrap_err().contains("index 2 is outside an array of length 2"));
    assert!(write(int(0), text("a")).unwrap_err().contains("this array holds int items, so it can't hold text"));
    assert!(write(text("a"), int(0)).unwrap_err().contains("an index must be int, got text"));
}

#[test]
fn arrays_grow_by_push_only_with_items_that_fit() {
    let push = |array: Value, ty: Ty, item: OperandType| {
        let mut code = vec![set(c(array), 0), op(Opcode::GetProp, vec![R(0), prop("push"), R(1)])];
        code.extend((0..9).map(|_| call(R(1), vec![item.clone()], 2)));
        code.push(op(Opcode::ArrayLen, vec![R(0), R(3)]));
        shown(vec![main_fn(&[ty, Ty::Any, Ty::Any, Ty::Int], code, 3)])
    };
    assert_eq!(push(ints(&[]), Ty::IntArray, int(1)), Ok("Int(9)".to_string()));
    assert_eq!(push(array(vec![]), Ty::Array, text("a")), Ok("Int(9)".to_string()));
    assert!(push(floats(&[]), Ty::FloatArray, int(1)).unwrap_err().contains("holds float items, so it can't hold int"));
}

#[test]
fn arithmetic_on_arrays_of_numbers_goes_item_by_item() {
    let run = |opcode, left: Value, right: Value| {
        let code = vec![
            // One place where the types are known before, and one where they aren't.
            op(opcode, vec![c(left.clone()), c(right.clone()), R(0)]),
            set(c(left), 1),
            set(c(right), 2),
            op(opcode, vec![R(1), R(2), R(1)]),
            op(Opcode::Eq, vec![R(0), R(1), R(3)]),
            op(Opcode::JumpTrue, vec![R(3), Offset(2)]),
            op(Opcode::Trap, vec![text("the results differ")]),
        ];
        shown(vec![main_fn(&[Ty::Any, Ty::Any, Ty::Any, Ty::Bool], code, 0)])
    };
    let shown = |value: Value| Ok(show(&value));
    let error = |message: &str| Err(format!("Process 0 error: in 'main': {message}"));
    assert_eq!(run(Opcode::Add, ints(&[1, 2, 3]), ints(&[10, 20])), error("the arrays have different lengths, 3 and 2"));
    assert_eq!(run(Opcode::Add, ints(&[1, 2]), ints(&[10, 20])), shown(ints(&[11, 22])));
    assert_eq!(run(Opcode::Div, ints(&[1, 2]), ints(&[1, 0])), error("division by zero"));
    assert_eq!(run(Opcode::Rem, ints(&[1, 2]), Value::Int(0)), error("division by zero"));
    assert_eq!(run(Opcode::Sub, Value::Int(10), ints(&[1, 2])), shown(ints(&[9, 8])));
    assert_eq!(run(Opcode::Mul, floats(&[1.0, 2.0]), Value::Float(0.5)), shown(floats(&[0.5, 1.0])));
    assert_eq!(run(Opcode::Div, Value::Float(1.0), floats(&[2.0, 0.0])), shown(floats(&[0.5, f64::INFINITY])));
    assert_eq!(run(Opcode::Add, ints(&[1, 2]), Value::Float(0.5)), shown(floats(&[1.5, 2.5])));
    assert_eq!(run(Opcode::Mul, ints(&[1, 2]), floats(&[0.5, 2.0])), shown(floats(&[0.5, 4.0])));
    assert_eq!(run(Opcode::Rem, floats(&[5.0]), Value::Int(2)), shown(floats(&[1.0])));
    assert_eq!(run(Opcode::Add, ints(&[]), floats(&[])), shown(floats(&[])));
    assert_eq!(run(Opcode::Mul, ints(&[1, 2]), Value::Int(3)), shown(ints(&[3, 6])));
    assert_eq!(run(Opcode::Div, ints(&[i64::MIN, 9]), Value::Int(-1)), shown(ints(&[i64::MIN, -9])));
    assert_eq!(run(Opcode::Div, floats(&[1.0, 2.0]), floats(&[2.0, 2.0])), shown(floats(&[0.5, 1.0])));
}

#[test]
fn a_cycle_survives_collections_and_can_be_compared() {
    // a = [a, 1], b = [b, 1], [a == b, a]
    let code = vec![
        set(int(1), 0),
        op(Opcode::MakeEnv, vec![R(1), RegisterList(vec![0, 0])]),
        op(Opcode::ArraySet, vec![R(1), int(0), R(1)]),
        op(Opcode::MakeEnv, vec![R(2), RegisterList(vec![0, 0])]),
        op(Opcode::ArraySet, vec![R(2), int(0), R(2)]),
        op(Opcode::Eq, vec![R(1), R(2), R(3)]),
        op(Opcode::MakeEnv, vec![R(1), RegisterList(vec![3, 1])]),
    ];
    let types = [Ty::Any, Ty::Array, Ty::Array, Ty::Bool];
    assert_eq!(shown(vec![main_fn(&types, code, 1)]), Ok("[Bool(true),[#1,Int(1),],]".to_string()));
}

/// Builds a list of `n` pairs, each in the `list` of the next, and throws away as much again.
fn churn(n: i64) -> Function {
    use Opcode::*;
    let types = [Ty::Int, Ty::Any, Ty::Text, Ty::Array, PAIR, Ty::Bool, Ty::Any];
    let code = vec![
        set(int(0), 0),
        op(MakeEnv, vec![R(3), RegisterList(vec![])]),
        op(BuildString, vec![text("pair "), R(0), R(2)]),
        op(NewStruct, vec![prop("Pair"), RegisterList(vec![0, 1, 2, 3]), R(4)]),
        op(MakeEnv, vec![R(3), RegisterList(vec![4])]),
        op(BuildString, vec![R(2), text(" is garbage"), R(2)]),
        op(IAddRCR, vec![R(0), int(1), R(0)]),
        op(ILtRCR, vec![R(0), int(n), R(5)]),
        op(JumpTrue, vec![R(5), Offset(-6)]),
    ];
    main_fn(&types, code, 3)
}

#[test]
fn a_long_chain_survives_and_garbage_goes() {
    let chain = |value: Value| {
        let (mut value, mut n) = (value, 0);
        loop {
            let next = match &value {
                Value::Array(items) => items.read().unwrap().first().cloned(),
                Value::Object(object) => object.read().unwrap().get_property("list"),
                other => panic!("{other:?}"),
            };
            match next {
                Some(next) => value = next,
                None => return n / 2,
            }
            n += 1;
        }
    };
    for (engine, n) in [
        (IonVM::new_native as fn(_) -> _, 50_000),
        (IonVM::new_native_checked, 300),
    ] {
        assert_eq!(chain(finish(engine(program(vec![churn(n)])).unwrap()).unwrap()), n);
    }
}

#[test]
fn what_a_process_gives_another_is_a_copy() {
    use Opcode::*;
    // The worker changes its array and sends it back.
    let worker = function("worker", Ty::Any, &[Ty::Any, Ty::Array], Ty::Any, &[], vec![
        op(ArraySet, vec![Argument(1), int(0), int(99)]),
        op(Send, vec![Argument(0), Argument(1)]),
        op(Ret, vec![int(0)]),
    ]);
    let main = main_fn(&[Ty::Any, Ty::Array, Ty::Int, Ty::Any], vec![
        set(int(1), 0),
        op(MakeEnv, vec![R(1), RegisterList(vec![0])]),
        op(Spawn, vec![named("worker"), Offset(2), OperandType::SelfProc, R(1), R(2)]),
        op(Receive, vec![R(3)]),
        op(MakeEnv, vec![R(1), RegisterList(vec![1, 3])]),
    ], 1);
    for engine in [IonVM::new, IonVM::new_native, IonVM::new_native_checked] {
        let result = finish(engine(program(vec![main.clone(), worker.clone()])).unwrap());
        assert_eq!(show(&result.unwrap()), "[[Int(1),],[Int(99),],]");
    }
}

#[test]
fn processes_count_together_in_a_shared_array() {
    use Opcode::*;
    let types = [Ty::Int, Ty::Any, Ty::Any, Ty::Bool];
    let worker = function("worker", Ty::Any, &[Ty::Int, Ty::SharedInts], Ty::Any, &types, vec![
        set(int(0), 0),
        op(GetProp, vec![Argument(1), prop("add"), R(1)]),
        call(R(1), vec![int(0), int(1)], 2),
        op(IAddRCR, vec![R(0), int(1), R(0)]),
        op(ILtRCR, vec![R(0), int(1000), R(3)]),
        op(JumpTrue, vec![R(3), Offset(-4)]),
        op(Send, vec![Argument(0), int(0)]),
        op(Ret, vec![int(0)]),
    ]);
    let mut code = vec![set(c(ints(&[0, 7])), 0), op(Share, vec![R(0), OperandType::Type(Ty::Int), R(1)])];
    code.extend((0..4).map(|_| {
        op(Spawn, vec![named("worker"), Offset(2), OperandType::SelfProc, R(1), R(2)])
    }));
    code.extend((0..4).map(|_| op(Receive, vec![R(3)])));
    code.extend([
        op(GetIndex, vec![R(1), int(0), R(2)]),
        op(ArraySet, vec![R(1), int(1), R(2)]),
    ]);
    let main = main_fn(&[Ty::IntArray, Ty::SharedInts, Ty::Int, Ty::Any], code, 1);
    for engine in [IonVM::new, IonVM::new_native] {
        let result = finish(engine(program(vec![main.clone(), worker.clone()])).unwrap());
        assert_eq!(show(&result.unwrap()), "shared[4000, 4000]");
    }
}

#[test]
fn shared_arrays_check_places_and_items() {
    use Opcode::*;
    let run = |method: &str, args: Vec<OperandType>, floats_too: bool| {
        let (items, ty, item, shared) = if floats_too {
            (floats(&[1.5, 2.0]), Ty::FloatArray, Ty::Float, Ty::SharedFloats)
        } else {
            (ints(&[1, 2]), Ty::IntArray, Ty::Int, Ty::SharedInts)
        };
        let code = vec![
            set(c(items), 0),
            op(Share, vec![R(0), OperandType::Type(item), R(1)]),
            op(GetProp, vec![R(1), prop(method), R(2)]),
            call(R(2), args, 3),
            op(GetIndex, vec![R(1), int(0), R(4)]),
            op(MakeEnv, vec![R(5), RegisterList(vec![3, 4])]),
        ];
        shown(vec![main_fn(&[ty, shared, Ty::Any, Ty::Any, Ty::Any, Ty::Array], code, 5)])
    };
    let float = |n| c(Value::Float(n));
    assert_eq!(run("add", vec![int(0), int(5)], false), Ok("[Int(1),Int(6),]".to_string()));
    assert_eq!(run("add", vec![int(0), float(0.5)], true), Ok("[1.5,2.0,]".to_string()));
    assert_eq!(run("swap_if", vec![int(0), int(1), int(9)], false), Ok("[Bool(true),Int(9),]".to_string()));
    assert_eq!(run("swap_if", vec![int(0), int(2), int(9)], false), Ok("[Bool(false),Int(1),]".to_string()));
    assert_eq!(run("swap_if", vec![int(0), float(1.5), float(3.0)], true), Ok("[Bool(true),3.0,]".to_string()));
    assert!(run("add", vec![int(2), int(5)], false).unwrap_err().contains("index 2 is outside"));
    assert!(run("add", vec![int(0), float(5.0)], false).unwrap_err().contains("so it can't hold float"));
}

#[test]
fn a_general_array_can_be_shared_if_its_items_fit() {
    let run = |items: Vec<Value>, item: Ty| {
        let shared = if item == Ty::Int { Ty::SharedInts } else { Ty::SharedFloats };
        let code = vec![set(c(array(items)), 0), op(Opcode::Share, vec![R(0), OperandType::Type(item), R(1)])];
        shown(vec![main_fn(&[Ty::Array, shared], code, 1)])
    };
    assert_eq!(run(vec![Value::Int(4), Value::Int(-1)], Ty::Int), Ok("shared[4, -1]".to_string()));
    assert!(run(vec![Value::Int(4), Value::Nil], Ty::Int).unwrap_err().contains("so it can't hold nil"));
    assert!(run(vec![Value::Int(4)], Ty::Float).unwrap_err().contains("so it can't hold int"));
}

#[test]
fn a_spawned_closure_takes_copies_of_what_it_captured() {
    use Opcode::*;
    let types = [Ty::Any, Ty::Any, Ty::Array, Ty::Fn(Arc::new(FnSig { params: vec![Ty::Any], ret: Ty::Any })), Ty::Int, Ty::Any];
    let main = main_fn(&types, vec![
        set(int(1), 0),
        op(MakeEnv, vec![R(2), RegisterList(vec![0, 1])]),
        op(MakeClosure, vec![named("closure"), R(2), R(3)]),
        op(Spawn, vec![R(3), Offset(1), int(10), R(4)]),
        call(R(3), vec![int(100)], 5),
    ], 5);
    for engine in [IonVM::new, IonVM::new_native, IonVM::new_native_checked] {
        let result = finish(engine(program(vec![main.clone()])).unwrap());
        assert_eq!(show(&result.unwrap()), "Int(101)");
    }
}

// ---- Random programs ----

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
}

fn closure_type() -> Ty {
    Ty::Fn(Arc::new(FnSig { params: vec![Ty::Any], ret: Ty::Any }))
}

struct Writer<'a> {
    random: &'a mut Random,
    registers: Vec<Ty>,
    code: Vec<Instruction>,
}

/// Every type in the random programs, as often as it has registers.
fn kinds() -> Vec<Ty> {
    let mut kinds = Vec::new();
    for (ty, count) in [
        (Ty::Int, 3),
        (Ty::Float, 1),
        (Ty::Bool, 2),
        (Ty::Text, 3),
        (Ty::IntArray, 2),
        (Ty::FloatArray, 1),
        (Ty::Array, 3),
        (PAIR, 3),
        (TREE, 3),
        (closure_type(), 2),
        (Ty::SharedInts, 1),
        (Ty::Any, 5),
    ] {
        kinds.extend(vec![ty; count]);
    }
    kinds
}

impl Writer<'_> {
    fn add(&mut self, opcode: Opcode, operands: Vec<OperandType>) {
        self.code.push(op(opcode, operands));
    }

    /// A register of exactly this type. The first ones hold the program's values.
    fn register(&mut self, ty: &Ty) -> usize {
        let kinds = kinds();
        let known: Vec<usize> = (0..kinds.len()).filter(|i| kinds[*i] == *ty).collect();
        self.random.pick(&known)
    }

    fn reg(&mut self, ty: &Ty) -> OperandType {
        R(self.register(ty))
    }

    /// Something of any type.
    fn some(&mut self) -> OperandType {
        let ty = self.random.pick(&kinds());
        if self.random.below(6) == 0 { self.constant(&ty) } else { self.reg(&ty) }
    }

    /// Somewhere to put a value of this type.
    fn to(&mut self, ty: &Ty) -> OperandType {
        if self.random.below(3) == 0 { self.reg(&Ty::Any) } else { self.reg(ty) }
    }

    fn new_register(&mut self, ty: Ty) -> usize {
        self.registers.push(ty);
        self.registers.len() - 1
    }

    fn constant(&mut self, ty: &Ty) -> OperandType {
        match ty {
            Ty::Int => int(self.random.pick(&[0, 1, 2, 3, 0, 1, -1, 7, i64::MAX])),
            Ty::Float => c(Value::Float(self.random.pick(&[0.0, 1.0, -2.5, f64::NAN]))),
            Ty::Bool => c(Value::Bool(self.random.below(2) == 0)),
            Ty::Text => text(self.random.pick(&["", "a", "b", " eight bytes and more ", "héllo"])),
            Ty::IntArray => c(ints(&[1, 2, 3])),
            Ty::FloatArray => c(floats(&[1.0, f64::NAN])),
            Ty::Array => c(array(vec![Value::Int(1), array(vec![]), Value::String("in".to_string())])),
            _ => c(Value::Nil),
        }
    }

    /// Give every register a value.
    fn start(&mut self) {
        for (register, ty) in kinds().iter().enumerate() {
            self.fresh(ty, register);
        }
    }

    fn fresh(&mut self, ty: &Ty, to: usize) {
        use Opcode::*;
        match ty {
            Ty::SharedInts => {
                let from = self.reg(&Ty::IntArray);
                self.add(Share, vec![from, OperandType::Type(Ty::Int), R(to)]);
            }
            Ty::Fn(_) => {
                let (list, other) = (self.reg(&Ty::Array), self.random.below(2) == 0);
                let captured = self.new_register(Ty::Array);
                let first = self.register(&Ty::Int);
                let second = self.register(&Ty::Any);
                self.add(MakeEnv, vec![R(captured), RegisterList(vec![first, second])]);
                self.add(MakeClosure, vec![named("closure"), if other { list } else { R(captured) }, R(to)]);
            }
            Ty::Named(0) => {
                let fields = [Ty::Int, Ty::Any, Ty::Text, Ty::Array].map(|ty| self.register(&ty));
                self.add(NewStruct, vec![prop("Pair"), RegisterList(fields.to_vec()), R(to)]);
            }
            Ty::Named(_) => {
                let (variant, payload) = self.random.pick(&[
                    ("leaf", vec![]),
                    ("one", vec![Ty::Int]),
                    ("two", vec![Ty::Any, Ty::Text]),
                    ("pair", vec![PAIR]),
                ]);
                let payload = payload.iter().map(|ty| self.register(ty)).collect();
                self.add(EMakeEnum, vec![text("Tree"), text(variant), RegisterList(payload), R(to)]);
            }
            ty => {
                let value = self.constant(ty);
                self.add(LoadConst, vec![value, R(to)]);
            }
        }
    }

    fn index(&mut self) -> OperandType {
        match self.random.below(12) {
            0 => self.reg(&Ty::Any),
            1 => self.reg(&Ty::Int),
            n => int((n % 2) as i64),
        }
    }

    fn method(&mut self, owner: OperandType, name: &str, args: Vec<OperandType>) {
        let method = self.new_register(Ty::Any);
        let to = self.register(&Ty::Any);
        self.add(Opcode::GetProp, vec![owner, prop(name), R(method)]);
        self.code.push(call(R(method), args, to));
    }

    fn pattern(&mut self, ty: &Ty, depth: usize) -> Pattern {
        let sub = |this: &mut Self| {
            if depth == 0 { Pattern::Wildcard } else { this.pattern(&Ty::Any, depth - 1) }
        };
        match self.random.below(8) {
            0 => Pattern::Wildcard,
            1 => Pattern::Bind(self.register(&Ty::Any)),
            2 => {
                let ty = self.random.pick(&[Ty::Int, Ty::Text, Ty::Bool, Ty::Float]);
                match self.constant(&ty) {
                    OperandType::Constant(value) => Pattern::Literal(value),
                    _ => unreachable!(),
                }
            }
            3 => Pattern::IntRange(Some(0), Some(3), self.random.below(2) == 0),
            4 => {
                let items = self.random.below(4);
                Pattern::Tuple((0..items).map(|_| sub(self)).collect())
            }
            5 => {
                let name = self.random.pick(&["n", "any", "name", "zz"]);
                Pattern::Object(vec![(name.to_string(), sub(self))])
            }
            _ if *ty != PAIR => {
                let text = |s: &str| Pattern::Literal(Value::String(s.to_string()));
                let (variant, payload) = self.random.pick(&[("leaf", 0), ("one", 1), ("two", 2), ("pair", 1)]);
                let mut properties = vec![("@@".to_string(), text(variant))];
                if self.random.below(3) > 0 {
                    properties.push(("@".to_string(), text("Tree")));
                }
                for i in 0..payload {
                    properties.push((format!("@payload_{}", i), sub(self)));
                }
                Pattern::Object(properties)
            }
            _ => Pattern::Wildcard,
        }
    }

    fn statement(&mut self) {
        use Opcode::*;
        match self.random.below(30) {
            0 | 1 => {
                let to = self.random.below(kinds().len());
                let ty = kinds()[to].clone();
                self.fresh(&ty, to);
            }
            2 => {
                let from = self.some();
                let to = self.reg(&Ty::Any);
                self.add(LoadConst, vec![from, to]);
            }
            3 => {
                let ty = self.random.pick(&kinds());
                let (from, to) = (self.reg(&ty), self.reg(&ty));
                self.add(LoadConst, vec![from, to]);
            }
            4 => {
                let opcode = self.random.pick(&[Add, Add, Sub, Mul, Div, Rem]);
                let (mut left, mut right) = (self.some(), self.some());
                // A text times a number can get too long.
                if opcode == Mul || self.random.below(3) == 0 {
                    left = self.reg(&Ty::IntArray);
                    right = if self.random.below(2) == 0 { int(2) } else { self.reg(&Ty::IntArray) };
                }
                let to = self.reg(&Ty::Any);
                self.add(opcode, vec![left, right, to]);
            }
            5 => {
                let opcode = self.random.pick(&[Eq, Eq, Neq, Lt, Le, Gt, Ge]);
                let (left, right) = (self.some(), self.some());
                let to = self.to(&Ty::Bool);
                self.add(opcode, vec![left, right, to]);
            }
            6 => {
                let ty = self.random.pick(&kinds());
                let (left, right, to) = (self.reg(&ty), self.reg(&ty), self.to(&Ty::Bool));
                self.add(Eq, vec![left, right, to]);
            }
            7 => {
                let count = self.random.below(4);
                let mut parts: Vec<_> = (0..count).map(|_| self.some()).collect();
                parts.push(self.to(&Ty::Text));
                self.add(BuildString, parts);
            }
            8 => {
                let (left, right, to) = (self.some(), self.some(), self.to(&Ty::Text));
                self.add(SConcatRRR, vec![left, right, to]);
            }
            9 => {
                // Not everything: the order of an object's fields isn't fixed.
                let ty = self.random.pick(&[Ty::Int, Ty::Text, Ty::Float, Ty::IntArray]);
                let (value, to) = (self.reg(&ty), self.to(&Ty::Text));
                self.add(FormatValue, vec![value, to]);
            }
            10 => {
                let items = self.random.below(4);
                let items = (0..items).map(|_| self.random.below(kinds().len())).collect();
                let to = self.to(&Ty::Array);
                self.add(MakeEnv, vec![to, RegisterList(items)]);
            }
            11 | 12 => {
                let (name, ty) = self.random.pick(&[("n", Ty::Int), ("any", Ty::Any), ("name", Ty::Text), ("list", Ty::Array)]);
                if self.random.below(2) == 0 {
                    let (from, to) = (self.reg(&PAIR), self.to(&ty));
                    self.add(GetProp, vec![from, prop(name), to]);
                } else {
                    let (to, value) = (self.reg(&PAIR), self.reg(&ty));
                    self.add(SetProp, vec![to, prop(name), value]);
                }
            }
            13 => {
                let name = self.random.pick(&["n", "any", "name", "list", "zz", "length", "@", "@payload_0"]);
                let (from, to) = (self.some(), self.reg(&Ty::Any));
                self.add(GetProp, vec![from, prop(name), to]);
            }
            14 => {
                let to = self.register(&Ty::Any);
                self.add(NewObject, vec![R(to)]);
                for _ in 0..self.random.below(4) {
                    let name = self.random.pick(&["n", "any", "zz"]);
                    let value = self.some();
                    self.add(SetProp, vec![R(to), prop(name), value]);
                }
            }
            15 | 16 => {
                let (array, index) = (self.array(), self.index());
                let to = self.reg(&Ty::Any);
                self.add(GetIndex, vec![array, index, to]);
            }
            17 | 18 => {
                let index = self.index();
                if self.random.below(2) == 0 {
                    let (array, item) = (self.reg(&Ty::Array), self.some());
                    self.add(ArraySet, vec![array, index, item]);
                } else {
                    let array = self.random.pick(&[Ty::IntArray, Ty::SharedInts]);
                    let (array, item) = (self.reg(&array), self.reg(&Ty::Int));
                    self.add(ArraySet, vec![array, index, item]);
                }
            }
            19 => {
                let ty = self.random.pick(&[Ty::Array, Ty::IntArray]);
                let owner = self.reg(&ty);
                match self.random.below(4) {
                    0 | 1 => {
                        let item = if ty == Ty::Array { self.some() } else { self.reg(&Ty::Int) };
                        self.method(owner, "push", vec![item]);
                    }
                    2 => self.method(owner, "pop", vec![]),
                    _ => {
                        let index = self.index();
                        self.method(owner, "get", vec![index]);
                    }
                }
            }
            20 => {
                let (owner, n) = (self.reg(&PAIR), self.reg(&Ty::Int));
                self.method(owner, "bump", vec![n]);
            }
            21 => {
                let owner = self.reg(&Ty::Text);
                if self.random.below(2) == 0 {
                    self.method(owner, "split", vec![text(" ")]);
                } else {
                    self.method(owner, "trim", vec![]);
                }
            }
            22 | 23 => {
                let (function, arg) = (self.reg(&closure_type()), self.some());
                let to = self.register(&Ty::Any);
                self.code.push(call(function, vec![arg], to));
            }
            24 => {
                // Usually it is a value of that type.
                let to = self.random.below(kinds().len());
                let ty = kinds()[to].clone();
                let (from, any) = (self.reg(&ty), self.reg(&Ty::Any));
                if self.random.below(20) > 0 {
                    self.add(LoadConst, vec![from, any.clone()]);
                }
                self.add(Cast, vec![any, OperandType::Type(ty), R(to)]);
            }
            28 | 29 => {
                // A method of a value whose type is only known while it runs. Not `to_int`: its result
                // needs the Result type, which this program lacks.
                let (name, args) = self.random.pick(&[("bump", 1), ("push", 1), ("get", 1), ("trim", 0), ("repeat", 1), ("length", 0)]);
                let owner = self.reg(&Ty::Any);
                let method = self.new_register(Ty::Any);
                self.add(GetProp, vec![owner, prop(name), R(method)]);
                let args = (0..args).map(|_| if self.random.below(2) == 0 { int(1) } else { self.some() }).collect();
                let to = self.register(&Ty::Any);
                self.code.push(call(R(method), args, to));
            }
            26 | 27 => {
                // A message to the process itself is a copy, so a change after sending doesn't show.
                let message = self.some();
                self.add(Send, vec![OperandType::SelfProc, message]);
                if self.random.below(2) == 0 {
                    self.statement();
                }
                let to = self.reg(&Ty::Any);
                self.add(Receive, vec![to]);
            }
            _ => {
                let ty = self.random.pick(&[Ty::Any, TREE, PAIR, Ty::Array]);
                let value = self.reg(&ty);
                let arms = 1 + self.random.below(3);
                let mut operands = vec![value, Offset(arms as i64)];
                let hit = self.reg(&Ty::Int);
                for arm in 0..arms {
                    let pattern = self.pattern(&ty, 2);
                    // Each arm lands on its own `load_const`, then leaves.
                    operands.extend([OperandType::Pattern(pattern), Offset(1 + 2 * arm as i64)]);
                }
                operands.push(Offset(1 + 2 * arms as i64));
                self.add(Match, operands);
                for arm in 0..arms {
                    self.add(LoadConst, vec![int(arm as i64), hit.clone()]);
                    self.add(Jump, vec![Offset(2 * (arms - arm) as i64 - 1)]);
                }
                self.add(Nop, vec![]);
            }
        }
    }

    fn array(&mut self) -> OperandType {
        let ty = self.random.pick(&[Ty::Array, Ty::Array, Ty::IntArray, Ty::FloatArray, Ty::SharedInts, Ty::Any, PAIR]);
        self.reg(&ty)
    }
}

fn random_main(random: &mut Random) -> Function {
    use Opcode::*;
    let mut writer = Writer { random, registers: kinds(), code: Vec::new() };
    writer.start();
    let (counter, again) = (writer.new_register(Ty::Int), writer.new_register(Ty::Bool));
    writer.code.push(set(int(0), counter));
    let top = writer.code.len();
    // Texts start anew in each round, or they would double again and again.
    for (register, ty) in kinds().iter().enumerate() {
        if matches!(ty, Ty::Text | Ty::Any) {
            writer.fresh(ty, register);
        }
    }
    for _ in 0..5 + writer.random.below(25) {
        if writer.random.below(4) > 0 {
            writer.statement();
            continue;
        }
        // Sometimes, or not at all.
        let condition = writer.some();
        let jump = writer.code.len();
        writer.add(Nop, vec![]);
        writer.statement();
        let length = (writer.code.len() - jump) as i64;
        writer.code[jump] = op(JumpFalse, vec![condition, Offset(length)]);
        writer.add(Nop, vec![]);
    }
    writer.add(IAddRCR, vec![R(counter), int(1), R(counter)]);
    writer.add(ILtRCR, vec![R(counter), int(3), R(again)]);
    let back = top as i64 - writer.code.len() as i64;
    writer.add(JumpTrue, vec![R(again), Offset(back)]);
    let result = writer.new_register(Ty::Array);
    writer.add(MakeEnv, vec![R(result), RegisterList((0..kinds().len()).collect())]);
    let (registers, code) = (writer.registers, writer.code);
    main_fn(&registers, code, result)
}

/// `RUNS` and `SEED` choose how many programs to try, and which.
#[test]
fn random_programs_with_objects_agree_on_both_engines() {
    let env = |name: &str, default: u64| std::env::var(name).ok().and_then(|n| n.parse().ok()).unwrap_or(default);
    let (runs, seed) = (env("RUNS", 300), env("SEED", 1));
    let mut finished = 0;
    for run in seed..seed + runs {
        let mut random = Random(run.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        random.next();
        let main = random_main(&mut random);
        let result = std::panic::catch_unwind(|| all(vec![main]).is_ok());
        finished += result.unwrap_or_else(|_| panic!("SEED={run} RUNS=1 fails")) as u64;
    }
    eprintln!("{finished} of {runs} programs ran to their end");
    assert!(runs < 100 || finished * 5 > runs, "too few programs run to their end: {finished} of {runs}");
}

#[test]
fn a_frozen_array_reads_the_same_on_every_engine() {
    use Opcode::*;
    let code = vec![
        set(c(ints(&[5, 6, 7])), 0),
        call(named("freeze"), vec![R(0)], 1),
        op(GetProp, vec![R(1), prop("0"), R(2)]),
        op(GetIndex, vec![R(2), int(1), R(3)]),
        op(GetProp, vec![R(2), prop("length"), R(4)]),
        op(MakeEnv, vec![R(5), RegisterList(vec![3, 4])]),
    ];
    let main = main_fn(&[Ty::IntArray, Ty::Any, Ty::Any, Ty::Any, Ty::Any, Ty::Array], code, 5);
    let result = shown(vec![main, builtin("freeze")]);
    assert_eq!(result, Ok("[Int(6),Int(3),]".to_string()));
}

#[test]
fn a_frozen_array_is_frozen_and_refuses_changes() {
    use Opcode::*;
    let run = |change: Vec<Instruction>| {
        let mut code = vec![
            set(c(ints(&[5, 6, 7])), 0),
            call(named("freeze"), vec![R(0)], 1),
            op(GetProp, vec![R(1), prop("0"), R(2)]),
        ];
        code.extend(change);
        code.push(call(named("is_frozen"), vec![R(2)], 4));
        code.push(op(MakeEnv, vec![R(5), RegisterList(vec![3, 4])]));
        let main = main_fn(&[Ty::IntArray, Ty::Any, Ty::Any, Ty::Any, Ty::Any, Ty::Array], code, 5);
        // Frozen-ness is tracked by the interpreter; native code gets a copy it may change.
        let vm = IonVM::new(program(vec![main, builtin("freeze"), builtin("is_frozen")])).unwrap();
        finish(vm).map(|value| show(&value))
    };
    assert_eq!(run(vec![op(GetIndex, vec![R(2), int(2), R(3)])]), Ok("[Int(7),Bool(true),]".to_string()));
    let error = run(vec![op(ArraySet, vec![R(2), int(0), int(9)])]).unwrap_err();
    assert!(error.contains("frozen"), "{error}");
}

#[test]
fn a_frozen_array_goes_to_another_process_without_a_copy() {
    use Opcode::*;
    let worker = function("worker", Ty::Any, &[Ty::Any, Ty::Any], Ty::Any, &[Ty::Any], vec![
        op(GetIndex, vec![Argument(1), int(0), R(0)]),
        op(Send, vec![Argument(0), R(0)]),
        op(Ret, vec![int(0)]),
    ]);
    let code = vec![
        set(c(ints(&[5, 6, 7])), 0),
        call(named("freeze"), vec![R(0)], 1),
        op(GetProp, vec![R(1), prop("0"), R(2)]),
        op(Spawn, vec![named("worker"), Offset(2), OperandType::SelfProc, R(2), R(3)]),
        op(Receive, vec![R(4)]),
    ];
    let main = main_fn(&[Ty::IntArray, Ty::Any, Ty::Any, Ty::Any, Ty::Any], code, 4);
    let vm = IonVM::new(program(vec![main, worker, builtin("freeze")])).unwrap();
    assert_eq!(finish(vm).map(|value| show(&value)), Ok("Int(5)".to_string()));
}
