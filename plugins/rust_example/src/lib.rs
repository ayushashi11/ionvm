//! An example Rust plugin. It uses the VM's own values, so it must be built with the same rustc
//! and vmm as the VM that loads it:
//!
//!     cargo build --release -p rust_example
//!
//! and then load target/release/librust_example.so from a program.

use vmm::builtin::native::rust::Registry;
use vmm::lang::types::Value;

fn register(registry: &mut Registry) {
    registry.define("rust_math.square", |_call, args| match args {
        [Value::Int(n)] => Ok(Value::Int(n.wrapping_mul(*n))),
        [other] => Err(format!("square takes an int, not {}", vmm::bytecode::types::describe(other))),
        _ => Err(format!("square takes 1 argument, not {}", args.len())),
    });
    // Sums an [int] in place, without copying it.
    registry.define("rust_math.total", |_call, args| match args {
        [Value::IntArray(items)] => Ok(Value::Int(items.read().unwrap().iter().fold(0i64, |a, b| a.wrapping_add(*b)))),
        _ => Err("total takes an [int]".to_string()),
    });
}

vmm::ionvm_rust_plugin!(register);
