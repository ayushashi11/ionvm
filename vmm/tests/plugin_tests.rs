//! The plugin ABI: a C plugin (tests/plugins/abi_test.c, built here with the system's C compiler)
//! and Rust plugins defined in this file.
#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use vmm::builtin::native::{loader, rust};
use vmm::bytecode::instruction::{Bytecode, Instruction, NativeDeclaration, OperandType};
use vmm::bytecode::opcode::Opcode;
use vmm::lang::types::{Function, FunctionType, Value};
use vmm::vm::IonVM;

fn r(register: usize) -> OperandType {
    OperandType::Register(register)
}

fn int(n: i64) -> OperandType {
    OperandType::Constant(Value::Int(n))
}

fn text(s: &str) -> OperandType {
    OperandType::Constant(Value::String(s.to_string()))
}

fn prop(s: &str) -> OperandType {
    OperandType::Property(s.to_string())
}

fn op(opcode: Opcode, operands: Vec<OperandType>) -> Instruction {
    Instruction::new(opcode, operands)
}

fn set(value: OperandType, register: usize) -> Instruction {
    op(Opcode::LoadConst, vec![value, r(register)])
}

fn call(name: &str, args: Vec<OperandType>, dst: usize) -> Instruction {
    let mut operands = vec![OperandType::Function(name.to_string()), OperandType::Offset(args.len() as i64)];
    operands.extend(args);
    operands.push(r(dst));
    op(Opcode::Call, operands)
}

fn ret(register: usize) -> Instruction {
    op(Opcode::Ret, vec![r(register)])
}

fn function(name: &str, params: usize, code: Vec<Instruction>) -> Function {
    Function::new(name.to_string(), code, 16, params, FunctionType::Regular)
}

/// The C test plugin, built once.
fn c_plugin() -> String {
    static BUILT: OnceLock<String> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/plugins/abi_test.c");
            let out = std::env::temp_dir().join(format!("ionvm_abi_test_{}.so", std::process::id()));
            let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
            let status = std::process::Command::new(cc)
                .args(["-std=c11", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", "-o"])
                .arg(&out)
                .arg(&source)
                .status()
                .expect("a C compiler to build the test plugin");
            assert!(status.success(), "the test plugin should compile");
            out.to_string_lossy().into_owned()
        })
        .clone()
}

/// Tests run one at a time: the plugin counts closed handles for the whole test binary.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn alone() -> std::sync::MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner())
}

fn run(functions: Vec<Function>) -> Result<Value, String> {
    let bytecode = Bytecode {
        functions,
        entry_point: "main".to_string(),
        native_declarations: vec![NativeDeclaration { lib_name: c_plugin(), namespace: "test".to_string() }],
        object_inits: vec![],
        layouts: None,
    };
    let mut vm = IonVM::new(bytecode)?;
    vm.run()?;
    Ok(vm.entrypoint_return().unwrap_or(Value::Nil))
}

fn main_only(code: Vec<Instruction>) -> Result<Value, String> {
    run(vec![function("main", 0, code)])
}

fn ints(value: &Value) -> Vec<i64> {
    match value {
        Value::IntArray(items) => items.read().unwrap().clone(),
        Value::Array(items) => items
            .read()
            .unwrap()
            .iter()
            .map(|item| match item {
                Value::Int(n) => *n,
                other => panic!("not an int: {other:?}"),
            })
            .collect(),
        other => panic!("not an array: {other:?}"),
    }
}

#[test]
fn numbers_texts_and_arrays_cross() {
    let _alone = alone();
    let added = main_only(vec![call("test.add", vec![int(40), int(2)], 0), ret(0)]);
    assert_eq!(added, Ok(Value::Int(42)));
    let shouted = main_only(vec![call("test.shout", vec![text("héllo\0there")], 0), ret(0)]);
    assert_eq!(shouted, Ok(Value::String("HéLLO\0THERE!".to_string())), "texts are pointer and length, so a 0 byte stays");
    let array = Value::IntArray(Arc::new(RwLock::new(vec![1, 2, 3, 4])));
    let summed = main_only(vec![call("test.sum", vec![OperandType::Constant(array)], 0), ret(0)]);
    assert_eq!(summed, Ok(Value::Int(10)));
    let squares = main_only(vec![call("test.squares", vec![int(5)], 0), ret(0)]).unwrap();
    assert_eq!(ints(&squares), vec![0, 1, 4, 9, 16]);
}

#[test]
fn a_wrong_argument_never_reaches_the_plugin() {
    let _alone = alone();
    let error = main_only(vec![call("test.add", vec![text("one"), int(2)], 0), ret(0)]).unwrap_err();
    assert!(error.contains("'test.add' takes int as argument 1, not text"), "{error}");
    let error = main_only(vec![call("test.add", vec![int(1)], 0), ret(0)]).unwrap_err();
    assert!(error.contains("takes 2 arguments, not 1"), "{error}");
}

#[test]
fn a_failing_plugin_ends_only_its_process_with_its_message() {
    let _alone = alone();
    let error = main_only(vec![call("test.squares", vec![int(-1)], 0), ret(0)]).unwrap_err();
    assert!(error.contains("squares needs a count of at least 0"), "{error}");
}

#[test]
fn a_result_the_host_didnt_make_is_refused() {
    let _alone = alone();
    let error = main_only(vec![call("test.forged", vec![], 0), ret(0)]).unwrap_err();
    assert!(error.contains("the host didn't make"), "{error}");
}

fn closed_so_far() -> i64 {
    match main_only(vec![call("test.closed", vec![], 0), ret(0)]) {
        Ok(Value::Int(n)) => n,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_handle_works_until_it_is_closed_and_closes_once() {
    let _alone = alone();
    let before = closed_so_far();
    let code = vec![
        call("test.counter_open", vec![int(5)], 0),
        call("test.counter_next", vec![r(0)], 1),
        call("test.counter_next", vec![r(0)], 2),
        op(Opcode::Mul, vec![r(1), r(2), r(3)]),
        call("test.counter_close", vec![r(0)], 4),
        ret(3),
    ];
    assert_eq!(main_only(code), Ok(Value::Int(30)));
    assert_eq!(closed_so_far(), before + 1);

    let used_after_close = vec![
        call("test.counter_open", vec![int(5)], 0),
        call("test.counter_close", vec![r(0)], 1),
        call("test.counter_next", vec![r(0)], 2),
        ret(2),
    ];
    let error = main_only(used_after_close).unwrap_err();
    assert!(error.contains("closed, of another kind, or owned by another process"), "{error}");
    let closed_twice = vec![
        call("test.counter_open", vec![int(5)], 0),
        call("test.counter_close", vec![r(0)], 1),
        call("test.counter_close", vec![r(0)], 1),
        ret(1),
    ];
    let error = main_only(closed_twice).unwrap_err();
    assert!(error.contains("already closed"), "{error}");
    assert_eq!(closed_so_far(), before + 3, "each handle closed exactly once");
}

#[test]
fn a_handle_left_open_closes_when_its_process_ends() {
    let _alone = alone();
    let before = closed_so_far();
    let code = vec![call("test.counter_open", vec![int(1)], 0), set(int(7), 1), ret(1)];
    assert_eq!(main_only(code), Ok(Value::Int(7)));
    assert_eq!(closed_so_far(), before + 1);
}

#[test]
fn a_handle_sent_away_moves_with_it() {
    let _alone = alone();
    // main spawns a worker with the handle, then tries to use the handle itself.
    let worker = function("worker", 1, vec![set(int(0), 1), ret(1)]);
    let main = function(
        "main",
        0,
        vec![
            call("test.counter_open", vec![int(1)], 0),
            op(Opcode::Spawn, vec![OperandType::Function("worker".to_string()), OperandType::Offset(1), r(0), r(1)]),
            call("test.counter_next", vec![r(0)], 2),
            ret(2),
        ],
    );
    let error = run(vec![main, worker]).unwrap_err();
    assert!(error.contains("owned by another process"), "{error}");
}

#[test]
fn a_plugin_reads_and_changes_an_object_by_handle() {
    let _alone = alone();
    let code = vec![
        op(Opcode::NewObject, vec![r(0)]),
        op(Opcode::SetProp, vec![r(0), prop("x"), int(4)]),
        call("test.move_x", vec![r(0), int(3)], 1),
        op(Opcode::GetProp, vec![r(0), prop("x"), r(2)]),
        op(Opcode::Mul, vec![r(1), r(2), r(3)]),
        ret(3),
    ];
    assert_eq!(main_only(code), Ok(Value::Int(49)), "the plugin changed the object itself, not a copy");
    let not_an_object = main_only(vec![call("test.move_x", vec![int(1), int(3)], 1), ret(1)]).unwrap_err();
    assert!(not_an_object.contains("takes object as argument 1, not int"), "{not_an_object}");
}

#[test]
fn records_and_lists_are_copies_both_ways() {
    let _alone = alone();
    let code = vec![
        call("test.pair", vec![int(1), text("b")], 0),
        op(Opcode::GetProp, vec![r(0), prop("right"), r(1)]),
        ret(1),
    ];
    assert_eq!(main_only(code), Ok(Value::String("b".to_string())));
    let list = Value::Array(Arc::new(RwLock::new(vec![Value::Int(1), Value::String("x".into()), Value::Nil])));
    let described = main_only(vec![call("test.describe", vec![OperandType::Constant(list)], 0), ret(0)]).unwrap();
    assert_eq!(ints(&described), vec![7, 1003]);
}

#[test]
fn a_plugin_calls_back_into_the_program() {
    let _alone = alone();
    let twice = function("twice", 1, vec![op(Opcode::Add, vec![OperandType::Argument(0), OperandType::Argument(0), r(0)]), ret(0)]);
    let main = function("main", 0, vec![call("test.through_vm", vec![int(21)], 0), ret(0)]);
    assert_eq!(run(vec![main, twice.clone()]), Ok(Value::Int(42)));

    let value = Value::Function(Arc::new(RwLock::new(twice.clone())));
    let main = function("main", 0, vec![call("test.apply", vec![OperandType::Constant(value)], 0), ret(0)]);
    assert_eq!(run(vec![main, twice]), Ok(Value::Int(20)));

    let waits = function("twice", 1, vec![op(Opcode::Receive, vec![r(0)]), ret(0)]);
    let main = function("main", 0, vec![call("test.through_vm", vec![int(21)], 0), ret(0)]);
    let error = run(vec![main, waits]).unwrap_err();
    assert!(error.contains("waits for a message"), "{error}");
}

#[test]
fn rust_plugins_use_the_vms_own_values() {
    let _alone = alone();
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        loader::define_rust_functions(|registry: &mut rust::Registry| {
            let files = registry.kind::<Vec<i64>>("test.rust_list");
            registry.define("rust.square", |_call, args| match args {
                [Value::Int(n)] => Ok(Value::Int(n.wrapping_mul(*n))),
                _ => Err("square takes an int".to_string()),
            });
            registry.define("rust.push_all", |_call, args| match args {
                [Value::IntArray(items), Value::Int(n)] => {
                    items.write().unwrap().push(*n);
                    Ok(Value::Nil)
                }
                _ => Err("push_all takes an [int] and an int".to_string()),
            });
            registry.define("rust.list_new", move |call, _args| Ok(call.handle(files, vec![1, 2])));
            registry.define("rust.list_len", move |call, args| {
                let list = call.resource(files, &args[0]).ok_or("not an open list")?;
                Ok(Value::Int(list.len() as i64))
            });
            registry.define("rust.twice", |call, args| call.call_function("twice", args.to_vec()));
        })
        .unwrap();
    });
    let squared = main_only(vec![call("rust.square", vec![int(9)], 0), ret(0)]);
    assert_eq!(squared, Ok(Value::Int(81)));
    let array = Arc::new(RwLock::new(vec![1]));
    let pushed = main_only(vec![call("rust.push_all", vec![OperandType::Constant(Value::IntArray(Arc::clone(&array))), int(2)], 0), ret(0)]);
    assert_eq!(pushed, Ok(Value::Nil));
    assert_eq!(*array.read().unwrap(), vec![1, 2], "the plugin got the array itself");
    let len = main_only(vec![call("rust.list_new", vec![], 0), call("rust.list_len", vec![r(0)], 1), ret(1)]);
    assert_eq!(len, Ok(Value::Int(2)));
    let error = main_only(vec![call("rust.square", vec![text("x")], 0), ret(0)]).unwrap_err();
    assert!(error.contains("square takes an int"), "{error}");
    let twice = function("twice", 1, vec![op(Opcode::Add, vec![OperandType::Argument(0), OperandType::Argument(0), r(0)]), ret(0)]);
    let main = function("main", 0, vec![call("rust.twice", vec![int(4)], 0), ret(0)]);
    assert_eq!(run(vec![main, twice]), Ok(Value::Int(8)));
}

#[test]
fn a_plugin_for_another_abi_is_refused() {
    let _alone = alone();
    let dir = std::env::temp_dir().join(format!("ionvm_old_abi_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("old.c");
    std::fs::write(&source, "const unsigned IONVM_PLUGIN_ABI = 1; int ionvm_plugin_init(void) { return 0; }\n").unwrap();
    let out = dir.join("old.so");
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
    assert!(std::process::Command::new(cc).args(["-shared", "-fPIC", "-o"]).arg(&out).arg(&source).status().unwrap().success());
    let error = vmm::builtin::native::load_native_library(&out.to_string_lossy(), "old").unwrap_err();
    assert!(error.contains("built for plugin ABI 1"), "{error}");
}
