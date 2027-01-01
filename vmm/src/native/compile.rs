//! Checked bytecode to machine code: the program as a whole.
//!
//! `plan` decides which functions can be native, `translate` writes the code of each one, and this
//! module puts them together.
//!
//! Each instruction does what the interpreter does for it, errors included. The compiler starts from
//! the bytecode as the checker saw it, before the interpreter's own optimizer changes it.

use std::collections::{BTreeMap, HashMap};
use std::mem::transmute;

use cranelift_codegen::Context as Function;
use cranelift_codegen::ir::{AbiParam, Signature, Type, types as ir};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{ArenaMemoryProvider, JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module, default_libcall_names};

use super::plan::{Facts, Plan, Unsupported, through_vm};
use super::shape::*;
use super::stack::MAX_FRAME;
use super::translate::{Emitter, Translator};
use super::values::{Image, Runtime};
use super::{Callable, Entry, EntryFn, Failure, NativeProgram, Static};
use crate::bytecode::instruction::Bytecode;
use crate::bytecode::types::{LayoutKind, Ty};
use crate::lang::types::Value;

/// Address space for the machine code of one program.
const CODE_SIZE: usize = 256 << 20;

/// The memory that holds the machine code.
pub(super) struct Code(Option<JITModule>);

// SAFETY: after `compile` the module is only kept for its memory, and freed.
unsafe impl Send for Code {}
unsafe impl Sync for Code {}

impl Drop for Code {
    fn drop(&mut self) {
        if let Some(module) = self.0.take() {
            // SAFETY: the VM drops its program after every process, so nothing runs this code.
            unsafe { module.free_memory() };
        }
    }
}

pub(super) fn compile(bytecode: &Bytecode, checking: bool) -> Result<NativeProgram, String> {
    let facts = Facts::new(bytecode);
    let mut plans = BTreeMap::new();
    let mut skipped = BTreeMap::new();
    for (i, function) in bytecode.functions.iter().enumerate() {
        match facts.plan(function) {
            Ok(plan) => {
                plans.insert(i, plan);
            }
            Err(reason) => {
                skipped.insert(i, reason);
            }
        }
    }
    loop {
        skip_users(bytecode, &mut plans, &mut skipped);
        match build(&facts, &plans, &skipped, checking)? {
            Built::Program(program) => return Ok(*program),
            Built::Failed(failed) => {
                for (function, reason) in failed {
                    plans.remove(&function);
                    skipped.insert(function, reason);
                }
            }
        }
    }
}

/// A function can't be native if it needs one that isn't, unless it can call that one through the
/// VM.
fn skip_users(
    bytecode: &Bytecode,
    plans: &mut BTreeMap<usize, Plan>,
    skipped: &mut BTreeMap<usize, Unsupported>,
) {
    loop {
        let before = skipped.len();
        plans.retain(|user, plan| {
            for index in plan.needs.iter().filter(|index| skipped.contains_key(index)) {
                let function = &bytecode.functions[*index];
                if plan.strict.contains(index) || !through_vm(function) {
                    skipped.insert(*user, format!("calls '{}'", function.name));
                    return false;
                }
                plan.vm_calls.insert(*index);
            }
            true
        });
        if skipped.len() == before {
            return;
        }
    }
}

enum Built {
    Program(Box<NativeProgram>),
    /// These functions can't be compiled after all.
    Failed(Vec<(usize, Unsupported)>),
}

/// What all functions of a program share while they are compiled.
pub(super) struct Build<'a> {
    pub facts: &'a Facts<'a>,
    pub plans: &'a BTreeMap<usize, Plan<'a>>,
    pub ids: HashMap<usize, FuncId>,
    pub runtime: Runtime,
    pub failures: Vec<Failure>,
    /// The address of the table of `Callable`s.
    pub callables: u64,
    /// The shapes of `none` and `some`, for `Help::Pop` and `Help::Get`.
    pub option: Option<u32>,
    /// The shapes of `err` and `ok`, for `Help::Get`.
    pub result: Option<u32>,
    pub checking: bool,
    texts: HashMap<String, usize>,
    statics: Vec<Static>,
}

impl Build<'_> {
    /// The address of a text that never moves.
    pub fn text(&mut self, text: &str) -> u64 {
        if let Some(at) = self.texts.get(text) {
            return self.statics[*at].address();
        }
        let mut words = vec![header(TEXT, 0), text.len() as u64];
        words.extend(text.as_bytes().chunks(8).map(|bytes| {
            let mut word = [0; 8];
            word[..bytes.len()].copy_from_slice(bytes);
            u64::from_le_bytes(word)
        }));
        self.texts.insert(text.to_string(), self.statics.len());
        self.statics.push(Static(words.into()));
        self.statics[self.statics.len() - 1].address()
    }

    pub fn name(&mut self, name: &str) -> u32 {
        let names = &mut self.runtime.names;
        let at = names.iter().position(|known| known == name).unwrap_or_else(|| {
            names.push(name.to_string());
            names.len() - 1
        });
        at as u32
    }

    pub fn ty(&mut self, ty: &Ty) -> u32 {
        let types = &mut self.runtime.types;
        let at = types.iter().position(|known| known == ty).unwrap_or_else(|| {
            types.push(ty.clone());
            types.len() - 1
        });
        at as u32
    }

    pub fn constant(&mut self, value: &Value) -> Result<u32, Unsupported> {
        let image = Image::new(value, &self.runtime).ok_or("uses a constant without a native form")?;
        self.runtime.constants.push(image);
        Ok(self.runtime.constants.len() as u32 - 1)
    }

    pub fn failure(&mut self, failure: Failure) -> i64 {
        self.failures.push(failure);
        self.failures.len() as i64 - 1
    }
}

/// The shapes of the options that `builtin::make_option` makes.
fn option_shapes(bytecode: &Bytecode, shapes: &Shapes) -> Option<u32> {
    let is_option = |name: &str| name == "__ionvm.prelude.Option" || name.ends_with(".Option");
    let (_, prototype) = bytecode.object_inits.iter().find(|(name, _)| is_option(name))?;
    let Some(Value::String(name)) = prototype.read().unwrap().get_property("@") else { return None };
    let layout = bytecode.layout(&name)?;
    let LayoutKind::Enum(_) = &layout.kind else { return None };
    let (none, some) = (shapes.of_variant(layout.id, "none")?, shapes.of_variant(layout.id, "some")?);
    let fits = shapes.shapes[none].slots.is_empty()
        && matches!(shapes.shapes[some].slots.as_slice(), [slot] if slot.ty == Ty::Any);
    (fits && none.max(some) < 1 << 16).then_some((none | some << 16) as u32)
}

/// The shapes of the results that `builtin::make_result` makes.
fn result_shapes(bytecode: &Bytecode, shapes: &Shapes) -> Option<u32> {
    let is_result = |name: &str| name == "__ionvm.prelude.Result" || name.ends_with(".Result");
    let (_, prototype) = bytecode.object_inits.iter().find(|(name, _)| is_result(name))?;
    let Some(Value::String(name)) = prototype.read().unwrap().get_property("@") else { return None };
    let layout = bytecode.layout(&name)?;
    let LayoutKind::Enum(_) = &layout.kind else { return None };
    let (err, ok) = (shapes.of_variant(layout.id, "err")?, shapes.of_variant(layout.id, "ok")?);
    let one_item = |shape: usize| matches!(shapes.shapes[shape].slots.as_slice(), [slot] if slot.ty == Ty::Any);
    (one_item(err) && one_item(ok) && err.max(ok) < 1 << 16).then_some((err | ok << 16) as u32)
}

/// The machine types that a value of this type is passed in.
pub(super) fn machine_types(ty: &Ty) -> &'static [Type] {
    match ty {
        Ty::Nil => &[],
        Ty::Float => &[ir::F64],
        Ty::Bool => &[ir::I8],
        // The tag, and the bits or the address.
        Ty::Any => &[ir::I64, ir::I64],
        _ => &[ir::I64],
    }
}

/// `context, this if it is used, captured values if it is a closure, arguments...`
fn signature(module: &JITModule, plan: &Plan) -> Signature {
    let mut sig = module.make_signature();
    let mut types = vec![ir::I64];
    if plan.uses_this {
        types.extend(machine_types(&plan.types.this));
    }
    if plan.captures() {
        types.push(ir::I64);
    }
    types.extend(plan.types.params.iter().flat_map(machine_types));
    sig.params.extend(types.into_iter().map(AbiParam::new));
    sig.returns.extend(machine_types(&plan.types.ret).iter().copied().map(AbiParam::new));
    sig
}

/// How a function is called as a value: `context, function, (tag, payload)...`.
pub(super) fn callable_signature(module: &JITModule, args: usize) -> Signature {
    let mut sig = module.make_signature();
    sig.params.extend(vec![AbiParam::new(ir::I64); 2 + 2 * args]);
    sig.returns.extend([AbiParam::new(ir::I64); 2]);
    sig
}

fn new_module(checking: bool) -> Result<JITModule, String> {
    let checking = if checking { "true" } else { "false" };
    let flags = [
        // Cranelift's own checks of its input and of how it assigns registers.
        ("enable_verifier", checking),
        ("regalloc_checker", checking),
        ("opt_level", "speed"),
        // Needed to learn the size of each frame, and to go through a stopped stack.
        ("preserve_frame_pointers", "true"),
        ("enable_probestack", "false"),
        ("unwind_info", "false"),
    ];
    let mut builder =
        JITBuilder::with_flags(&flags, default_libcall_names()).map_err(|e| e.to_string())?;
    // One block, so that every call between functions is in range.
    let memory = ArenaMemoryProvider::new_with_size(CODE_SIZE).map_err(|e| e.to_string())?;
    builder.memory_provider(Box::new(memory));
    Ok(JITModule::new(builder))
}

/// The places in a function where a collection can happen, and where its addresses are then.
type Stops = Vec<(FuncId, usize, Box<[u32]>)>;

/// Compile what is in `context`, and note its stack maps.
fn define(
    module: &mut JITModule,
    id: FuncId,
    context: &mut Function,
    stops: &mut Stops,
) -> Result<(), Unsupported> {
    module.define_function(id, context).map_err(|e| match e {
        cranelift_module::ModuleError::Compilation(cranelift_codegen::CodegenError::Verifier(errors)) => {
            format!("can't be compiled: {}", errors)
        }
        e => format!("can't be compiled: {}", e),
    })?;
    let code = context.compiled_code().ok_or("can't be compiled")?;
    let frame = code.buffer.frame_layout().map(|layout| layout.frame_to_fp_offset as usize);
    // The stack check at a function's start relies on this limit.
    if frame.is_none_or(|frame| frame + 64 > MAX_FRAME) {
        return Err("needs too much stack for one call".to_string());
    }
    for (offset, _, map) in code.buffer.user_stack_maps() {
        stops.push((id, *offset as usize, map.entries().map(|(_, at)| at).collect()));
    }
    module.clear_context(context);
    Ok(())
}

fn build(
    facts: &Facts,
    plans: &BTreeMap<usize, Plan>,
    skipped: &BTreeMap<usize, Unsupported>,
    checking: bool,
) -> Result<Built, String> {
    let bytecode = facts.bytecode;
    // Freed on every way out.
    let mut code = Code(Some(new_module(checking)?));
    let module = code.0.as_mut().unwrap();
    let mut callables: Box<[Callable]> = bytecode
        .functions
        .iter()
        .map(|f| Callable { code: std::ptr::null(), params: f.argument_count as u64 })
        .collect();
    let shapes = Shapes::new(bytecode.layouts.as_deref().unwrap_or_default());
    let no_items = Static(Box::new([header(ITEMS, 0), 0]));
    let mut build = Build {
        facts,
        plans,
        ids: HashMap::new(),
        failures: Vec::new(),
        callables: callables.as_ptr() as u64,
        option: option_shapes(bytecode, &shapes),
        result: result_shapes(bytecode, &shapes),
        checking,
        texts: HashMap::new(),
        runtime: Runtime {
            shapes,
            functions: bytecode.functions.iter().map(|f| f.types.clone()).collect(),
            function_names: bytecode.functions.iter().enumerate().map(|(i, f)| (f.name.clone(), i)).collect(),
            callable: vec![false; bytecode.functions.len()],
            empty: Static(Box::new([header(ARRAY, 0), 0, no_items.address()])),
            shared_shapes: {
                let layouts = bytecode.layouts.as_deref().unwrap_or_default();
                (0..layouts.len()).map(|id| crate::lang::shared::SharedShape::new(layouts, id as u32).ok()).collect()
            },
            ..Runtime::default()
        },
        statics: vec![no_items],
    };
    for plan in plans.values() {
        for index in &plan.values {
            build.runtime.callable[*index] = true;
        }
    }
    let is_value = build.runtime.callable.clone();
    for (i, plan) in plans {
        let sig = signature(module, plan);
        let id = module
            .declare_function(&format!("f{}", i), Linkage::Local, &sig)
            .map_err(|e| e.to_string())?;
        build.ids.insert(*i, id);
    }

    let mut frontend = FunctionBuilderContext::new();
    let mut context = module.make_context();
    let mut stops = Stops::new();
    let mut failed = Vec::new();
    let mut entry_ids = Vec::new();
    let mut callable_ids = Vec::new();
    for (i, plan) in plans {
        context.func.signature = signature(module, plan);
        let builder = FunctionBuilder::new(&mut context.func, &mut frontend);
        let emitter = Emitter::new(builder, module, &mut build, *i);
        let done = Translator::new(emitter, plan)
            .translate()
            .and_then(|()| define(module, build.ids[i], &mut context, &mut stops));
        if let Err(reason) = done {
            failed.push((*i, reason));
            // What is left in these belongs to the function that failed.
            frontend = FunctionBuilderContext::new();
            context = module.make_context();
            continue;
        }

        let mut entry = module.make_signature();
        entry.params.push(AbiParam::new(ir::I64));
        let callable = callable_signature(module, plan.types.params.len());
        let mut wrap = |name: String, sig: Signature, callable: bool| {
            let id = module.declare_function(&name, Linkage::Local, &sig).map_err(|e| e.to_string())?;
            context.func.signature = sig;
            let builder = FunctionBuilder::new(&mut context.func, &mut frontend);
            let emitter = Emitter::new(builder, module, &mut build, *i);
            if callable { emitter.callable(plan)? } else { emitter.entry(plan)? };
            define(module, id, &mut context, &mut stops)?;
            Ok::<FuncId, String>(id)
        };
        entry_ids.push((*i, wrap(format!("e{}", i), entry, false)?));
        if is_value[*i] {
            callable_ids.push((*i, wrap(format!("d{}", i), callable, true)?));
        }
    }
    if !failed.is_empty() {
        return Ok(Built::Failed(failed));
    }
    module.finalize_definitions().map_err(|e| e.to_string())?;

    for (id, offset, addresses) in stops {
        let place = module.get_finalized_function(id) as usize + offset;
        build.runtime.maps.0.insert(place, addresses);
    }
    let mut entries: Vec<Option<Entry>> = bytecode.functions.iter().map(|_| None).collect();
    for (i, id) in entry_ids {
        let plan = &plans[&i];
        // SAFETY: `Emitter::entry` made this function with exactly this signature.
        let run =
            unsafe { transmute::<*const u8, EntryFn>(module.get_finalized_function(id)) };
        entries[i] = Some(Entry {
            run,
            this: plan.uses_this.then(|| plan.types.this.clone()),
            captures: plan.captures(),
            params: plan.types.params.clone(),
        });
    }
    for (i, id) in callable_ids {
        callables[i].code = module.get_finalized_function(id);
    }
    Ok(Built::Program(Box::new(NativeProgram {
        entries,
        failures: build.failures,
        skipped: skipped
            .iter()
            .map(|(i, reason)| (bytecode.functions[*i].name.clone(), reason.clone()))
            .collect(),
        stacks: Default::default(),
        runtime: build.runtime,
        checking,
        _callables: callables,
        _statics: build.statics,
        _code: code,
    })))
}
