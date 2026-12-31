//! Plugins: native libraries a program loads. C, C++ and other languages use the C ABI of
//! include/ion_c_abi.h; Rust plugins use the VM's own types (see `rust`).

pub mod abi;
pub mod call;
pub mod loader;
pub mod plugin;
pub mod rust;

pub use call::Site;
pub use loader::{define_rust_functions, load_native_library};
/// Add `vm_ffi` functions to every worker. Not a plugin: see `define_rust_functions` for those.
pub use crate::builtin::ffi::register_everywhere as register_rust_plugin;
