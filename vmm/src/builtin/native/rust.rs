//! Rust plugins. A Rust plugin uses the VM's own types: it gets the arguments as [`Value`]s and
//! gives one back, without any copy. That only works when the plugin was built with the same
//! rustc and the same vmm as the VM, so the loader compares [`STAMP`] and refuses any other.
//!
//! A plugin is a `cdylib` that depends on vmm and says:
//!
//! ```ignore
//! fn register(registry: &mut vmm::builtin::native::rust::Registry) {
//!     registry.define("rust_math.square", |_call, args| match args {
//!         [vmm::lang::types::Value::Int(n)] => Ok(vmm::lang::types::Value::Int(n.wrapping_mul(*n))),
//!         _ => Err("square takes an int".to_string()),
//!     });
//! }
//! vmm::ionvm_rust_plugin!(register);
//! ```
//!
//! The plugin holds its own copy of vmm's code and statics, so everything that touches the VM's
//! state (handles, calling back into the program) goes through function pointers the VM fills in.

use std::ffi::c_void;
use std::marker::PhantomData;
use std::sync::Arc;

use super::call::Site;
use crate::lang::handle::{self, Close, Handle};
use crate::lang::types::Value;

/// The rustc and vmm this was built with. A plugin must have the same.
pub const STAMP: &str = concat!(env!("IONVM_RUSTC"), " / vmm ", env!("CARGO_PKG_VERSION"), "\0");

pub type Function = Box<dyn Fn(&mut Call, &[Value]) -> Result<Value, String> + Send + Sync>;

/// The VM's own handle functions, never the plugin's copies.
#[derive(Clone, Copy)]
pub struct Host {
    kind: fn(&str, Close) -> u32,
    make: fn(usize, u32, *mut c_void) -> Option<Arc<Handle>>,
    resource: fn(usize, u32, &Handle) -> Option<*mut c_void>,
    close: fn(usize, &Handle) -> bool,
}

pub(super) const HOST: Host = Host { kind: handle::kind, make: handle::make, resource: handle::resource, close: handle::close };

/// A kind of resource whose values are `T`.
pub struct Kind<T> {
    id: u32,
    of: PhantomData<fn() -> T>,
}

impl<T> Clone for Kind<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for Kind<T> {}

unsafe extern "C" fn drop_box<T>(resource: *mut c_void) {
    drop(unsafe { Box::from_raw(resource as *mut T) });
}

pub struct Registry {
    pub(super) host: Host,
    pub(super) functions: Vec<(String, Function)>,
}

impl Registry {
    pub fn define(&mut self, name: &str, function: impl Fn(&mut Call, &[Value]) -> Result<Value, String> + Send + Sync + 'static) {
        self.functions.push((name.to_string(), Box::new(function)));
    }

    /// Define a kind of resource. The VM drops a `T` when its handle is closed, collected, or its
    /// process ends.
    pub fn kind<T: Send + 'static>(&mut self, name: &str) -> Kind<T> {
        Kind { id: (self.host.kind)(name, drop_box::<T>), of: PhantomData }
    }
}

/// One call of a Rust plugin function.
pub struct Call<'a> {
    host: Host,
    site: &'a mut dyn Site,
}

impl<'a> Call<'a> {
    pub(super) fn new(site: &'a mut dyn Site) -> Self {
        Call { host: HOST, site }
    }

    /// The process that is calling.
    pub fn pid(&self) -> usize {
        self.site.pid()
    }

    /// Call a function of the program or a built-in one, in the calling process.
    pub fn call_function(&mut self, name: &str, args: Vec<Value>) -> Result<Value, String> {
        self.site.call_function(name, args)
    }

    /// Call a function value.
    pub fn call_value(&mut self, function: &Value, args: Vec<Value>) -> Result<Value, String> {
        self.site.call_value(function, args)
    }

    /// Give the program a handle to `resource`, owned by the calling process.
    pub fn handle<T: Send + 'static>(&mut self, kind: Kind<T>, resource: T) -> Value {
        let resource = Box::into_raw(Box::new(resource)) as *mut c_void;
        match (self.host.make)(self.pid(), kind.id, resource) {
            Some(handle) => Value::Handle(handle),
            None => {
                unsafe { drop_box::<T>(resource) };
                Value::Nil
            }
        }
    }

    /// The resource behind a handle, if it is open, of this kind, and owned by the calling process.
    /// Don't keep the reference across `call_function` or `call_value`.
    pub fn resource<T: Send + 'static>(&mut self, kind: Kind<T>, value: &Value) -> Option<&mut T> {
        let Value::Handle(handle) = value else { return None };
        let ptr = (self.host.resource)(self.pid(), kind.id, handle)?;
        Some(unsafe { &mut *(ptr as *mut T) })
    }

    /// Close a handle now. `false` if it was already closed or isn't owned by the calling process.
    pub fn close(&mut self, value: &Value) -> bool {
        match value {
            Value::Handle(handle) => (self.host.close)(self.pid(), handle),
            _ => false,
        }
    }
}

/// Export a Rust plugin's stamp and registration function.
#[macro_export]
macro_rules! ionvm_rust_plugin {
    ($register:path) => {
        #[unsafe(no_mangle)]
        pub extern "C" fn ionvm_rust_stamp() -> *const ::std::ffi::c_char {
            $crate::builtin::native::rust::STAMP.as_ptr() as *const ::std::ffi::c_char
        }

        #[unsafe(no_mangle)]
        pub fn ionvm_rust_register(registry: &mut $crate::builtin::native::rust::Registry) {
            $register(registry)
        }
    };
}
