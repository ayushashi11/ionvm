//! The functions that plugins define, and calling them.

use std::collections::HashMap;
use std::ffi::{c_char, CStr};
use std::sync::{Arc, Mutex, RwLock};

use super::abi::*;
use super::call::{self, Call, Site};
use super::rust;
use crate::lang::types::Value;

pub enum Body {
    C { function: IonFunction, params: Vec<u32>, result: u32, serial: Option<Mutex<()>> },
    Rust(rust::Function),
}

pub struct Plugin {
    pub name: String,
    pub library: String,
    pub body: Body,
}

static PLUGINS: RwLock<Option<HashMap<String, Arc<Plugin>>>> = RwLock::new(None);

pub fn find(name: &str) -> Option<Arc<Plugin>> {
    PLUGINS.read().unwrap().as_ref()?.get(name).cloned()
}

/// Add a function. `Err` if the name is taken.
pub fn add(plugin: Plugin) -> Result<(), String> {
    let mut plugins = PLUGINS.write().unwrap();
    let plugins = plugins.get_or_insert_with(HashMap::new);
    if let Some(other) = plugins.get(&plugin.name) {
        return Err(format!("'{}' from {} is already defined by {}", plugin.name, plugin.library, other.library));
    }
    plugins.insert(plugin.name.clone(), Arc::new(plugin));
    Ok(())
}

pub fn names() -> Vec<String> {
    PLUGINS.read().unwrap().as_ref().map(|p| p.keys().cloned().collect()).unwrap_or_default()
}

impl Plugin {
    pub fn call(&self, site: &mut dyn Site, args: &[Value]) -> Result<Value, String> {
        match &self.body {
            Body::Rust(function) => function(&mut rust::Call::new(site), args),
            Body::C { function, params, result, serial } => {
                if args.len() != params.len() {
                    return Err(format!("'{}' takes {} arguments, not {}", self.name, params.len(), args.len()));
                }
                let mut call = Call::new(site);
                let mut c_args = Vec::with_capacity(args.len());
                for (i, (arg, &want)) in args.iter().zip(params).enumerate() {
                    match call.arg(arg, want) {
                        Ok(arg) => c_args.push(arg),
                        Err(got) => {
                            return Err(format!(
                                "'{}' takes {} as argument {}, not {}",
                                self.name,
                                kind_name(want),
                                i + 1,
                                got
                            ));
                        }
                    }
                }
                let mut out = IonValue::nil();
                let status = {
                    let _turn = serial.as_ref().map(|lock| lock.lock().unwrap_or_else(|p| p.into_inner()));
                    let state = &mut call as *mut Call as *mut IonCall;
                    unsafe { function(state, c_args.as_ptr(), c_args.len(), &mut out) }
                };
                if let Some(message) = call.error.take() {
                    return Err(format!("in plugin function '{}': {}", self.name, message));
                }
                if status != 0 {
                    return Err(format!("plugin function '{}' failed with code {}", self.name, status));
                }
                if *result != ION_ANY && out.kind != *result {
                    return Err(format!(
                        "plugin function '{}' should give {}, but gave {}",
                        self.name,
                        kind_name(*result),
                        kind_name(out.kind)
                    ));
                }
                call.value(&out, 1000).map_err(|message| format!("plugin function '{}' gave {}", self.name, message))
            }
        }
    }
}

/// What `ionvm_plugin_init` defines into.
pub(super) struct Registry {
    pub library: String,
    pub functions: Vec<Plugin>,
    pub error: Option<String>,
}

fn known(kind: u32) -> bool {
    kind <= ION_HANDLE || kind == ION_ANY
}

unsafe extern "C" fn host_define(
    registry: *mut IonRegistry,
    name: *const c_char,
    function: IonFunction,
    params: *const u32,
    param_count: usize,
    result: u32,
    flags: u32,
) -> i32 {
    let registry = unsafe { &mut *(registry as *mut Registry) };
    let Some(name) = (!name.is_null()).then(|| unsafe { CStr::from_ptr(name) }.to_str().ok()).flatten() else {
        registry.error = Some("a function name that is missing or isn't UTF-8".to_string());
        return 1;
    };
    let params = if param_count == 0 { Vec::new() } else { unsafe { std::slice::from_raw_parts(params, param_count) }.to_vec() };
    if let Some(bad) = params.iter().chain([&result]).find(|kind| !known(**kind)) {
        registry.error = Some(format!("'{name}' uses unknown kind {bad}"));
        return 1;
    }
    if find(name).is_some() || registry.functions.iter().any(|f| f.name == name) {
        registry.error = Some(format!("'{name}' is already defined"));
        return 1;
    }
    let serial = (flags & ION_SERIAL != 0).then(|| Mutex::new(()));
    registry.functions.push(Plugin {
        name: name.to_string(),
        library: registry.library.clone(),
        body: Body::C { function, params, result, serial },
    });
    0
}

unsafe extern "C" fn host_kind(_registry: *mut IonRegistry, name: *const c_char, close: IonClose, kind: *mut u32) -> i32 {
    let Some(name) = (!name.is_null()).then(|| unsafe { CStr::from_ptr(name) }.to_str().ok()).flatten() else {
        return 1;
    };
    unsafe { *kind = crate::lang::handle::kind(name, close) };
    0
}

pub(super) static HOST: IonHost = IonHost {
    abi_version: ION_ABI_VERSION,
    size: std::mem::size_of::<IonHost>() as u32,
    define: host_define,
    text: call::host_text,
    ints: call::host_ints,
    floats: call::host_floats,
    list: call::host_list,
    record: call::host_record,
    kind: host_kind,
    handle: call::host_handle,
    resource: call::host_resource,
    close: call::host_close,
    field: call::host_field,
    set_field: call::host_set_field,
    length: call::host_length,
    item: call::host_item,
    set_item: call::host_set_item,
    fail: call::host_fail,
    call_function: call::host_call_function,
    call_value: call::host_call_value,
};
