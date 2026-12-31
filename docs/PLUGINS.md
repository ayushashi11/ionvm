# Plugins

A program loads native libraries through its native declarations. There are two kinds:

- **C ABI plugins**, for C, C++, Fortran, Pascal and anything else that can export a C function.
  The ABI is `include/ion_c_abi.h`, version 2. Example: `plugins/gui/libgui.cpp`.
- **Rust plugins**, which use the VM's own `Value`s, with no copies. Example: `plugins/rust_example`.

Plugin functions are looked up by their exact name, like `gui.show_message`, before the built-in
functions. Calls to them run in the interpreter.

## C ABI plugins

A plugin exports `IONVM_PLUGIN_ABI` (write `ION_PLUGIN_ABI_EXPORT;`) and
`int32_t ionvm_plugin_init(const IonHost* host, IonRegistry* registry)`, which defines functions:

```c
static const uint32_t two_ints[] = { ION_INT, ION_INT };
host->define(registry, "math.add", add, two_ints, 2, ION_INT, 0);
```

A function is `int32_t f(IonCall* call, const IonValue* args, size_t argc, IonValue* out)`.

The VM keeps these rules, so that a plugin can't break what the VM guarantees:

| Rule | What the VM does |
|------|------------------|
| Typed parameters and result | Checks every argument before the call and the result after it. A wrong value ends the calling process with an error and never reaches the plugin. |
| Arguments are borrowed | Texts (pointer and length, so a 0 byte is kept), number arrays, lists and records are read-only views, valid until the function returns. |
| Results are copied | A text, array, list or record result must be built with `host->text`, `ints`, `floats`, `list` or `record`; a pointer the host didn't make is refused. |
| Objects by handle | A parameter of kind `ION_OBJECT` is the object itself: `field`, `item` and `length` read it; `set_field` and `set_item` change it, with the field's type checked. Program types can't be changed. |
| Resources by handle | `host->kind` defines a kind with its close function, `host->handle` gives the program a handle, `host->resource` gets the pointer back. |
| Errors | `host->fail(call, "message")` and a non-zero return end only the calling process, with that message. |
| Callbacks | `host->call_function` and `host->call_value` run a function of the program in the calling process and wait for it. That function may not wait for a message. |
| Threads | A function may run on several workers at once, unless defined with `ION_SERIAL`. |

### Handles

A handle can't be made up, can't be used after it was closed (even once its slot is reused), and
only works in the process that owns it. Sending a handle in a message, or passing it to `spawn`,
moves it: the sender can no longer use it. The VM runs the close function exactly once: when the
program closes the handle, when the last copy of it is gone, or when its process ends. These rules
are proved in `model/IonHandles.lean` (in the project files) for every slot allocator; the code in
`vmm/src/lang/handle.rs` follows that model.

## Rust plugins

A Rust plugin is a `cdylib` that depends on `vmm`:

```rust
fn register(registry: &mut vmm::builtin::native::rust::Registry) {
    registry.define("rust_math.square", |_call, args| match args {
        [vmm::lang::types::Value::Int(n)] => Ok(vmm::lang::types::Value::Int(n.wrapping_mul(*n))),
        _ => Err("square takes an int".to_string()),
    });
}
vmm::ionvm_rust_plugin!(register);
```

It gets the arguments as the VM's own values, so it can change an array in place. Rust has no
stable ABI, so a Rust plugin must be built with the same rustc and vmm as the VM; the loader
compares their stamp and refuses any other. `Call` offers `call_function`, `call_value`, and
typed handles: `registry.kind::<T>(name)`, `call.handle(kind, value)`, `call.resource(kind, &v)`.

Beyond the stamp, a Rust plugin is trusted: it can do anything the VM can.
