//! Loading plugins: C ABI v2 (include/ion_c_abi.h) and Rust plugins built against this vmm.

use std::collections::HashSet;
use std::ffi::{c_char, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::abi::{IonPluginInit, IonRegistry, ION_ABI_VERSION};
use super::plugin::{self, Body, Plugin, Registry};
use super::rust;

static LOADED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Resolve library name to an absolute or canonical path
fn resolve_library_path(lib_name: &str) -> Option<PathBuf> {
    let p = Path::new(lib_name);
    if p.is_absolute() && p.exists() {
        return Some(p.to_path_buf());
    }

    // Check current directory
    if p.exists() {
        if let Ok(canon) = std::fs::canonicalize(p) {
            return Some(canon);
        }
    }

    // Check LD_LIBRARY_PATH
    if let Ok(ld_path) = std::env::var("LD_LIBRARY_PATH") {
        for dir in ld_path.split(':') {
            if dir.is_empty() {
                continue;
            }
            let candidate = Path::new(dir).join(lib_name);
            if candidate.exists() {
                if let Ok(canon) = std::fs::canonicalize(candidate) {
                    return Some(canon);
                }
            }
            if !lib_name.ends_with(".so") {
                let candidate_so = Path::new(dir).join(format!("{}.so", lib_name));
                if candidate_so.exists() {
                    if let Ok(canon) = std::fs::canonicalize(candidate_so) {
                        return Some(canon);
                    }
                }
            }
        }
    }

    // Check ./target/debug and ./target/release
    for target_dir in &["target/debug", "target/release"] {
        let candidate = Path::new(target_dir).join(lib_name);
        if candidate.exists() {
            if let Ok(canon) = std::fs::canonicalize(candidate) {
                return Some(canon);
            }
        }
    }

    None
}

unsafe fn symbol(library: *mut libc::c_void, name: &str) -> *mut libc::c_void {
    let name = CString::new(name).unwrap();
    unsafe { libc::dlsym(library, name.as_ptr()) }
}

/// Load a plugin named in a program's native declarations. Loading the same file again does
/// nothing.
pub fn load_native_library(lib_name: &str, _namespace: &str) -> Result<(), String> {
    let path = resolve_library_path(lib_name).unwrap_or_else(|| PathBuf::from(lib_name));
    let path = path.to_string_lossy().to_string();
    if !LOADED.lock().unwrap().get_or_insert_with(HashSet::new).insert(path.clone()) {
        return Ok(());
    }
    let result = unsafe { load(&path) };
    if result.is_err() {
        LOADED.lock().unwrap().as_mut().unwrap().remove(&path);
    }
    result
}

unsafe fn load(path: &str) -> Result<(), String> {
    let c_path = CString::new(path).map_err(|e| e.to_string())?;
    let library = unsafe { libc::dlopen(c_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if library.is_null() {
        let error = unsafe { libc::dlerror() };
        let error = if error.is_null() {
            "unknown error".to_string()
        } else {
            unsafe { CStr::from_ptr(error) }.to_string_lossy().into_owned()
        };
        return Err(format!("can't load plugin '{path}': {error}"));
    }
    // The library stays loaded for good: its functions may be called at any time.
    let stamp = unsafe { symbol(library, "ionvm_rust_stamp") };
    if !stamp.is_null() {
        return unsafe { load_rust(path, library, stamp) };
    }
    let version = unsafe { symbol(library, "IONVM_PLUGIN_ABI") };
    if version.is_null() {
        return Err(format!("'{path}' is not an IonVM plugin: it exports neither IONVM_PLUGIN_ABI nor ionvm_rust_stamp"));
    }
    let version = unsafe { *(version as *const u32) };
    if version != ION_ABI_VERSION {
        return Err(format!("plugin '{path}' is built for plugin ABI {version}, but this VM has ABI {ION_ABI_VERSION}"));
    }
    let init = unsafe { symbol(library, "ionvm_plugin_init") };
    if init.is_null() {
        return Err(format!("plugin '{path}' does not export ionvm_plugin_init"));
    }
    let init: IonPluginInit = unsafe { std::mem::transmute(init) };
    let mut registry = Registry { library: path.to_string(), functions: Vec::new(), error: None };
    let status = unsafe { init(&plugin::HOST, &mut registry as *mut Registry as *mut IonRegistry) };
    if let Some(error) = registry.error {
        return Err(format!("plugin '{path}': {error}"));
    }
    if status != 0 {
        return Err(format!("plugin '{path}' failed to start, with code {status}"));
    }
    registry.functions.into_iter().try_for_each(plugin::add)
}

unsafe fn load_rust(path: &str, library: *mut libc::c_void, stamp: *mut libc::c_void) -> Result<(), String> {
    let stamp: extern "C" fn() -> *const c_char = unsafe { std::mem::transmute(stamp) };
    let theirs = unsafe { CStr::from_ptr(stamp()) }.to_string_lossy().into_owned();
    let ours = rust::STAMP.trim_end_matches('\0');
    if theirs != ours {
        return Err(format!("Rust plugin '{path}' was built with {theirs}, but this VM with {ours}: rebuild the plugin"));
    }
    let register = unsafe { symbol(library, "ionvm_rust_register") };
    if register.is_null() {
        return Err(format!("Rust plugin '{path}' does not export ionvm_rust_register"));
    }
    let register: fn(&mut rust::Registry) = unsafe { std::mem::transmute(register) };
    let mut registry = rust::Registry { host: rust::HOST, functions: Vec::new() };
    register(&mut registry);
    register_rust(path, registry)
}

pub(super) fn register_rust(path: &str, registry: rust::Registry) -> Result<(), String> {
    registry.functions.into_iter().try_for_each(|(name, function)| {
        plugin::add(Plugin { name, library: path.to_string(), body: Body::Rust(function) })
    })
}

/// Define Rust plugin functions from inside the VM's own program, for tests and embedders.
pub fn define_rust_functions(register: impl FnOnce(&mut rust::Registry)) -> Result<(), String> {
    let mut registry = rust::Registry { host: rust::HOST, functions: Vec::new() };
    register(&mut registry);
    register_rust("(built in)", registry)
}
