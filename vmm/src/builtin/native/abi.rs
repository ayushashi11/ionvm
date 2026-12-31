//! The C types of include/ion_c_abi.h. Keep the two in step.

use std::ffi::{c_char, c_void};

pub const ION_ABI_VERSION: u32 = 2;

pub const ION_NIL: u32 = 0;
pub const ION_INT: u32 = 1;
pub const ION_FLOAT: u32 = 2;
pub const ION_BOOL: u32 = 3;
pub const ION_TEXT: u32 = 4;
pub const ION_INTS: u32 = 5;
pub const ION_FLOATS: u32 = 6;
pub const ION_LIST: u32 = 7;
pub const ION_RECORD: u32 = 8;
pub const ION_OBJECT: u32 = 9;
pub const ION_FUNCTION: u32 = 10;
pub const ION_HANDLE: u32 = 11;
pub const ION_ANY: u32 = 255;

pub const ION_SERIAL: u32 = 1;

pub fn kind_name(kind: u32) -> &'static str {
    match kind {
        ION_NIL => "nil",
        ION_INT => "int",
        ION_FLOAT => "float",
        ION_BOOL => "bool",
        ION_TEXT => "text",
        ION_INTS => "[int]",
        ION_FLOATS => "[float]",
        ION_LIST => "list",
        ION_RECORD => "record",
        ION_OBJECT => "object",
        ION_FUNCTION => "function",
        ION_HANDLE => "handle",
        ION_ANY => "any",
        _ => "unknown kind",
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IonText {
    pub ptr: *const c_char,
    pub len: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IonInts {
    pub ptr: *const i64,
    pub len: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IonFloats {
    pub ptr: *const f64,
    pub len: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IonList {
    pub items: *const IonValue,
    pub len: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IonRecord {
    pub name: IonText,
    pub fields: *const IonText,
    pub values: *const IonValue,
    pub len: usize,
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct IonHandle {
    pub slot: u64,
    pub generation: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union IonPayload {
    pub i: i64,
    pub f: f64,
    pub b: i32,
    pub text: IonText,
    pub ints: IonInts,
    pub floats: IonFloats,
    pub list: IonList,
    pub record: IonRecord,
    pub handle: IonHandle,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IonValue {
    pub kind: u32,
    pub _reserved: u32,
    pub value: IonPayload,
}

impl IonValue {
    pub fn nil() -> Self {
        IonValue { kind: ION_NIL, _reserved: 0, value: IonPayload { i: 0 } }
    }
    pub fn int(i: i64) -> Self {
        IonValue { kind: ION_INT, _reserved: 0, value: IonPayload { i } }
    }
    pub fn float(f: f64) -> Self {
        IonValue { kind: ION_FLOAT, _reserved: 0, value: IonPayload { f } }
    }
    pub fn bool(b: bool) -> Self {
        IonValue { kind: ION_BOOL, _reserved: 0, value: IonPayload { b: b as i32 } }
    }
    pub fn handle(kind: u32, handle: IonHandle) -> Self {
        IonValue { kind, _reserved: 0, value: IonPayload { handle } }
    }
}

/// One call of a plugin function; opaque to C.
pub type IonCall = c_void;
/// Where `ionvm_plugin_init` defines its functions; opaque to C.
pub type IonRegistry = c_void;

pub type IonFunction =
    unsafe extern "C" fn(call: *mut IonCall, args: *const IonValue, argc: usize, out: *mut IonValue) -> i32;
pub type IonClose = crate::lang::handle::Close;

#[repr(C)]
pub struct IonHost {
    pub abi_version: u32,
    pub size: u32,
    pub define: unsafe extern "C" fn(
        registry: *mut IonRegistry,
        name: *const c_char,
        function: IonFunction,
        params: *const u32,
        param_count: usize,
        result: u32,
        flags: u32,
    ) -> i32,
    pub text: unsafe extern "C" fn(call: *mut IonCall, ptr: *const c_char, len: usize, out: *mut IonValue) -> i32,
    pub ints: unsafe extern "C" fn(call: *mut IonCall, ptr: *const i64, len: usize, out: *mut IonValue) -> i32,
    pub floats: unsafe extern "C" fn(call: *mut IonCall, ptr: *const f64, len: usize, out: *mut IonValue) -> i32,
    pub list: unsafe extern "C" fn(call: *mut IonCall, items: *const IonValue, len: usize, out: *mut IonValue) -> i32,
    pub record: unsafe extern "C" fn(
        call: *mut IonCall,
        name: *const c_char,
        fields: *const *const c_char,
        values: *const IonValue,
        len: usize,
        out: *mut IonValue,
    ) -> i32,
    pub kind: unsafe extern "C" fn(registry: *mut IonRegistry, name: *const c_char, close: IonClose, kind: *mut u32) -> i32,
    pub handle: unsafe extern "C" fn(call: *mut IonCall, kind: u32, resource: *mut c_void, out: *mut IonValue) -> i32,
    pub resource:
        unsafe extern "C" fn(call: *mut IonCall, kind: u32, value: *const IonValue, resource: *mut *mut c_void) -> i32,
    pub close: unsafe extern "C" fn(call: *mut IonCall, value: *const IonValue) -> i32,
    pub field: unsafe extern "C" fn(call: *mut IonCall, object: *const IonValue, name: *const c_char, out: *mut IonValue) -> i32,
    pub set_field:
        unsafe extern "C" fn(call: *mut IonCall, object: *const IonValue, name: *const c_char, value: *const IonValue) -> i32,
    pub length: unsafe extern "C" fn(call: *mut IonCall, object: *const IonValue, len: *mut usize) -> i32,
    pub item: unsafe extern "C" fn(call: *mut IonCall, object: *const IonValue, index: usize, out: *mut IonValue) -> i32,
    pub set_item:
        unsafe extern "C" fn(call: *mut IonCall, object: *const IonValue, index: usize, value: *const IonValue) -> i32,
    pub fail: unsafe extern "C" fn(call: *mut IonCall, message: *const c_char) -> i32,
    pub call_function: unsafe extern "C" fn(
        call: *mut IonCall,
        name: *const c_char,
        args: *const IonValue,
        argc: usize,
        out: *mut IonValue,
    ) -> i32,
    pub call_value: unsafe extern "C" fn(
        call: *mut IonCall,
        function: *const IonValue,
        args: *const IonValue,
        argc: usize,
        out: *mut IonValue,
    ) -> i32,
}

pub type IonPluginInit = unsafe extern "C" fn(host: *const IonHost, registry: *mut IonRegistry) -> i32;
