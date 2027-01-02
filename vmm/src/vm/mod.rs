pub mod frame;
pub mod process;
pub mod optimizer;
pub mod executor;
pub mod simd;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Condvar, RwLock};
use crate::bytecode::instruction::{Bytecode, OperandType};
use crate::lang::types::{Function, Value};
use crate::native::NativeProgram;
use crate::vm::frame::Frame;
use crate::vm::process::{Process, ProcessState, WaitReason, WaitState};
pub use executor::ExecutionResult;

pub const PROC_REDUCTIONS: usize = 2_000;

pub struct SchedulerState {
    pub ready_queue: VecDeque<Process>,
    pub waiting_processes: HashMap<usize, (Process, WaitState)>,
    pub running_mailboxes: HashMap<usize, VecDeque<Value>>,
    pub process_monitors: HashMap<usize, Vec<usize>>,
    pub next_wait_id: u64,
    pub active_processes: usize,
    pub next_pid: usize,
    pub last_error: Option<String>,
    pub entrypoint_return: Option<Value>,
}


pub struct Scheduler {
    pub state: Mutex<SchedulerState>,
    pub cond: Condvar,
    pub bytecode: Arc<Bytecode>,
    pub function_indices: Arc<HashMap<String, usize>>,
    /// Machine code for the functions that have it. `None` runs everything in the interpreter.
    pub native: Option<NativeProgram>,
    /// Tells this VM's processes from those of another VM in the same OS process, for the table
    /// of signals (`lang::sync`), which is shared by all of them.
    pub vm_id: usize,
}

/// A process that is about to call `function`.
fn new_process(
    pid: usize,
    bytecode: &Bytecode,
    native: Option<&NativeProgram>,
    function: usize,
    value: Option<&Arc<RwLock<Function>>>,
    args: Vec<Value>,
    vm_id: usize,
) -> Result<Process, String> {
    let mut process = Process::new(pid, PROC_REDUCTIONS);
    process.sync_id = crate::lang::sync::key(vm_id, pid);
    match native.and_then(|native| native.start(bytecode, function, value, &args, pid, true)) {
        Some(call) => process.native = Some(call?),
        None => {
            let registers = bytecode.functions[function].register_count;
            process.frame_stack.push(Frame::new(function, registers, args, OperandType::Register(0)));
        }
    }
    Ok(process)
}

impl Scheduler {
    /// Start a process that calls a function by name. The caller must not keep using `args`.
    pub fn spawn_process(&self, func_name: &str, args: Vec<Value>) -> Result<usize, String> {
        self.spawn(func_name, None, args)
    }

    /// Start a process. `function` is the value it was started from, if there is one: it holds what
    /// a closure captured and the object that a method belongs to.
    pub(crate) fn spawn(
        &self,
        func_name: &str,
        function: Option<Arc<RwLock<Function>>>,
        args: Vec<Value>,
    ) -> Result<usize, String> {
        self.spawn_moving(func_name, function, args, &[], 0)
    }

    /// Start a process, and move `handles` from process `from` to it before it runs.
    pub(crate) fn spawn_moving(
        &self,
        func_name: &str,
        function: Option<Arc<RwLock<Function>>>,
        args: Vec<Value>,
        handles: &[Arc<crate::lang::handle::Handle>],
        from: usize,
    ) -> Result<usize, String> {
        let fn_idx = self
            .function_indices
            .get(func_name)
            .copied()
            .ok_or_else(|| format!("function '{}' not found", func_name))?;
        if let Some(types) = &self.bytecode.functions[fn_idx].types {
            let this = function.as_ref().and_then(|function| function.read().unwrap().bound_this.clone());
            types.check_call(func_name, &this.unwrap_or(Value::Nil), &args)?;
        }

        let pid = {
            let mut state = self.state.lock().unwrap();
            state.next_pid += 1;
            state.next_pid - 1
        };
        crate::lang::handle::give(handles, from, pid);
        let mut proc = new_process(pid, &self.bytecode, self.native.as_ref(), fn_idx, function.as_ref(), args, self.vm_id)?;
        if let (Some(frame), Some(function)) = (proc.frame_stack.last_mut(), function) {
            frame.closure_env = function.read().unwrap().closure_env.clone();
            frame.bound_function = Some(function);
        }
        let mut state = self.state.lock().unwrap();

        state.active_processes += 1;
        state.ready_queue.push_back(proc);
        self.cond.notify_one();
        Ok(pid)
    }

    pub fn send_message(&self, target_pid: usize, msg: Value) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        // 1. Target is waiting for a message: check reason and wake
        if let Some((mut target, wait_state)) = state.waiting_processes.remove(&target_pid) {
            let matched = match &wait_state.reason {
                WaitReason::AnyMessage => true,
                WaitReason::Scan => true,
                _ => false,
            };

            if matched {
                target.mailbox.push_back(msg);
                target.state = ProcessState::Running;
                state.ready_queue.push_back(target);
                self.cond.notify_one();
                return Ok(());
            } else {
                target.mailbox.push_back(msg);
                state.waiting_processes.insert(target_pid, (target, wait_state));
                return Ok(());
            }
        }
        // 2. Target is in ready_queue
        for p in state.ready_queue.iter_mut() {
            if p.id == target_pid {
                p.mailbox.push_back(msg);
                return Ok(());
            }
        }
        // 3. Target is currently executing on another worker thread
        state.running_mailboxes.entry(target_pid).or_default().push_back(msg);
        Ok(())
    }

    /// Move the processes that a firing woke from the waiting set to the ready queue. A process
    /// that is not parked yet finds its wake-up when it parks (`has_news`).
    pub(crate) fn wake_signalled(&self, state: &mut SchedulerState) {
        for pid in crate::lang::sync::take_pending(self.vm_id) {
            if let Some((mut process, wait)) = state.waiting_processes.remove(&pid) {
                if wait.reason == WaitReason::Signal || (wait.reason == WaitReason::Scan && !process.sig_tags.is_empty()) {
                    process.state = ProcessState::Running;
                    state.ready_queue.push_back(process);
                    self.cond.notify_one();
                } else {
                    state.waiting_processes.insert(pid, (process, wait));
                }
            }
        }
    }

    /// Is every live process parked with nothing left to wake it? Some process must be waiting on a
    /// signal or a cell (a plain wait for a message that nobody can send is left alone, as it
    /// always was), and none may have a timeout, wait for an outside event, or be running or ready.
    /// Then the words that say who waits for what.
    fn find_deadlock(&self, state: &SchedulerState) -> Option<String> {
        let waiting = &state.waiting_processes;
        if waiting.is_empty() || !state.ready_queue.is_empty() || state.active_processes != waiting.len() {
            return None;
        }
        let mut lines = Vec::new();
        let mut on_signal = false;
        for (pid, (process, wait)) in waiting {
            if wait.timeout.is_some() {
                return None;
            }
            let what = match &wait.reason {
                WaitReason::Signal => {
                    on_signal = true;
                    match process.sync_wait {
                        Some(signal) => format!("waits for {}", crate::lang::sync::describe(signal)),
                        None => "waits for a signal".to_string(),
                    }
                }
                WaitReason::AnyMessage | WaitReason::Scan => "waits for a message".to_string(),
                _ => return None,
            };
            lines.push((*pid, what));
        }
        if !on_signal {
            return None;
        }
        lines.sort();
        let mut report = String::from("deadlock: every live process is waiting, and nothing is left to wake them");
        for (pid, what) in lines {
            report.push_str(&format!("\n  process {pid} {what}"));
        }
        Some(report)
    }

    pub fn wake_timeout(&self, pid: usize, wait_id: u64) {
        let mut state = self.state.lock().unwrap();
        if let Some((_, wait_state)) = state.waiting_processes.get(&pid) {
            if wait_state.wait_id != wait_id {
                return;
            }
        } else {
            return;
        }

        let (mut process, wait_state) = state.waiting_processes.remove(&pid).unwrap();
        if wait_state.reason == WaitReason::Scan {
            // `recv_wait` runs again and sees it.
            process.scan.timed_out = true;
        } else if let Some(dst_reg) = wait_state.dst_reg {
            let val = wait_state.timeout_val.unwrap_or(Value::Nil);
            if let Some(frame) = process.frame_stack.last_mut() {
                if dst_reg < frame.registers.len() {
                    frame.registers[dst_reg] = val;
                }
                frame.pc += 1;
            }
        }
        process.state = ProcessState::Running;
        state.ready_queue.push_back(process);
        self.cond.notify_one();
    }
}

pub fn worker_loop(sched: Arc<Scheduler>) {
    loop {
        let mut state = sched.state.lock().unwrap();
        sched.wake_signalled(&mut state);
        while state.ready_queue.is_empty() {
            if state.active_processes == 0 {
                sched.cond.notify_all();
                return;
            }
            if let Some(report) = sched.find_deadlock(&state) {
                eprintln!("[IonVM] {report}");
                if state.last_error.is_none() {
                    state.last_error = Some(report);
                }
                // The parked processes are given up: their claims and guards are released.
                let parked: Vec<_> = state.waiting_processes.drain().collect();
                state.active_processes = 0;
                sched.cond.notify_all();
                drop(state);
                drop(parked);
                return;
            }
            state = sched.cond.wait(state).unwrap();
            sched.wake_signalled(&mut state);
            if state.active_processes == 0 && state.ready_queue.is_empty() {
                sched.cond.notify_all();
                return;
            }
        }

        let mut process = state.ready_queue.pop_front().unwrap();
        if let Some(pending) = state.running_mailboxes.remove(&process.id) {
            process.mailbox.extend(pending);
        }

        let (mut state, result) = loop {
            drop(state);
            process.reductions = PROC_REDUCTIONS;
            let result = executor::run_turn(&sched.bytecode, &mut process, &sched);

            state = sched.state.lock().unwrap();
            sched.wake_signalled(&mut state);
            if let Some(pending) = state.running_mailboxes.remove(&process.id) {
                process.mailbox.extend(pending);
            }
            // With nobody else in the queue, it is this process's turn again.
            if result == ExecutionResult::Continue && state.ready_queue.is_empty() {
                continue;
            }
            break (state, result);
        };

        match result {
            ExecutionResult::Continue => {
                // No need to wake another worker: this one takes the next process itself.
                process.state = ProcessState::Running;
                state.ready_queue.push_back(process);
            }
            ExecutionResult::Wait(wait_state) => {
                if process.has_news(&wait_state.reason) {
                    process.state = ProcessState::Running;
                    state.ready_queue.push_back(process);
                    sched.cond.notify_one();
                } else {
                    let wait_id = state.next_wait_id;
                    state.next_wait_id += 1;
                    let pid = process.id;
                    let timeout = wait_state.timeout;

                    let mut ws = *wait_state;
                    ws.wait_id = wait_id;
                    process.state = ProcessState::Waiting(ws.clone());
                    state.waiting_processes.insert(pid, (process, ws));

                    if let Some(duration) = timeout {
                        let sched_clone = Arc::clone(&sched);
                        std::thread::spawn(move || {
                            std::thread::sleep(duration);
                            sched_clone.wake_timeout(pid, wait_id);
                        });
                    }
                }
            }
            ExecutionResult::Terminate => {
                if process.id == 0 {
                    state.entrypoint_return = process.entrypoint_return.clone();
                }
                process.state = ProcessState::Terminated;
                crate::lang::handle::end(process.id);
                crate::lang::sync::process_end(process.sync_id);
                state.active_processes = state.active_processes.saturating_sub(1);
                if let Some(observers) = state.process_monitors.remove(&process.id) {
                    for obs_pid in observers {
                        if let Some((mut obs_proc, obs_wait)) = state.waiting_processes.remove(&obs_pid) {
                            if let Some(dst_reg) = obs_wait.dst_reg {
                                let exit_val = process.entrypoint_return.clone().unwrap_or(Value::Nil);
                                if let Some(frame) = obs_proc.frame_stack.last_mut() {
                                    if dst_reg < frame.registers.len() {
                                        frame.registers[dst_reg] = exit_val;
                                    }
                                    frame.pc += 1;
                                }
                            }
                            obs_proc.state = ProcessState::Running;
                            state.ready_queue.push_back(obs_proc);
                            sched.cond.notify_one();
                        }
                    }
                }
                if state.active_processes == 0 {
                    sched.cond.notify_all();
                }
            }
            ExecutionResult::Error(msg) => {
                eprintln!("[Process {} error]: {}", process.id, msg);
                if state.last_error.is_none() {
                    state.last_error = Some(format!("Process {} error: {}", process.id, msg));
                }
                process.state = ProcessState::Terminated;
                crate::lang::handle::end(process.id);
                crate::lang::sync::process_end(process.sync_id);
                state.active_processes = state.active_processes.saturating_sub(1);
                if state.active_processes == 0 {
                    sched.cond.notify_all();
                }
            }
        }
    }
}

pub struct IonVM {
    pub scheduler: Arc<Scheduler>,
    pub enable_cuda: bool,
}

impl IonVM {
    pub fn new(bytecode: Bytecode) -> Result<Self, String> {
        Self::new_with_options(bytecode, false, false)
    }

    pub fn new_with_options(bytecode: Bytecode, enable_cuda: bool, enable_jit: bool) -> Result<Self, String> {
        Self::load(bytecode, enable_cuda, enable_jit, None)
    }

    /// Run what can be native as native code, and the rest in the interpreter. The file must have types.
    pub fn new_native(bytecode: Bytecode) -> Result<Self, String> {
        Self::load(bytecode, false, false, Some(false))
    }

    /// Like `new_native`, but native code collects garbage at every allocation and checks every
    /// address it uses. This is slow. It is for finding mistakes in the VM.
    pub fn new_native_checked(bytecode: Bytecode) -> Result<Self, String> {
        Self::load(bytecode, false, false, Some(true))
    }

    fn load(mut bytecode: Bytecode, enable_cuda: bool, enable_jit: bool, native: Option<bool>) -> Result<Self, String> {
        // Load external native dynamic libraries declared in bytecode metadata
        for decl in &bytecode.native_declarations {
            crate::builtin::native_lib::load_native_library(&decl.lib_name, &decl.namespace)
                .map_err(|e| format!("Native library error: {}", e))?;
        }

        let mut function_indices = HashMap::new();
        let mut main_idx = None;

        crate::bytecode::verify::verify(&bytecode).map_err(|e| format!("Bytecode refused: {}", e))?;
        if bytecode.layouts.is_some() {
            for (_, object) in &bytecode.object_inits {
                object.write().unwrap().locked = true;
            }
        }

        // The compiler relies on what `verify` just proved, so it goes before the optimizer.
        let native = native.map(|checking| NativeProgram::compile(&bytecode, checking)).transpose()?;

        optimizer::optimize_bytecode(&mut bytecode);

        for (i, func) in bytecode.functions.iter_mut().enumerate() {
            if enable_jit && func.name != "main" {
                if let Some(native_fn) = crate::jit::translator::compile_function(func) {
                    func.jit_compiled_fn = Some(native_fn);
                }
            }
            function_indices.insert(func.name.clone(), i);
            if func.name == "main" {
                main_idx = Some(i);
            }
        }

        let mut jit_indices: HashMap<String, usize> = HashMap::new();
        for (i, func) in bytecode.functions.iter().enumerate() {
            if func.jit_compiled_fn.is_some() {
                jit_indices.insert(func.name.clone(), i);
            }
        }

        for func in bytecode.functions.iter_mut() {
            for inst in func.instructions.iter_mut() {
                if inst.opcode == crate::bytecode::opcode::Opcode::Call && !inst.operands.is_empty() {
                    if let OperandType::Function(ref name) = inst.operands[0] {
                        if let Some(&idx) = jit_indices.get(name) {
                            inst.opcode = crate::bytecode::opcode::Opcode::CallJit;
                            inst.operands[0] = OperandType::Offset(idx as i64);
                        }
                    }
                }
            }
        }

        let main_fn_index = main_idx.ok_or_else(|| "main function not found in bytecode".to_string())?;

        let mut ready_queue = VecDeque::new();
        let main_proc_id = 0;
        let vm_id = crate::lang::sync::new_vm();
        let main_proc =
            new_process(main_proc_id, &bytecode, native.as_ref(), main_fn_index, None, Vec::new(), vm_id)?;
        ready_queue.push_back(main_proc);

        let state = SchedulerState {
            ready_queue,
            waiting_processes: HashMap::new(),
            running_mailboxes: HashMap::new(),
            process_monitors: HashMap::new(),
            next_wait_id: 1,
            active_processes: 1,
            next_pid: 1,
            last_error: None,
            entrypoint_return: None,
        };


        let scheduler = Arc::new(Scheduler {
            vm_id,
            state: Mutex::new(state),
            cond: Condvar::new(),
            bytecode: Arc::new(bytecode),
            function_indices: Arc::new(function_indices),
            native,
        });

        Ok(IonVM { scheduler, enable_cuda })
    }

    pub fn spawn_process(&self, func_name: &str, args: Vec<Value>) -> Result<usize, String> {
        self.scheduler.spawn_process(func_name, args)
    }

    pub fn send_message(&self, target_pid: usize, msg: Value) -> Result<(), String> {
        self.scheduler.send_message(target_pid, msg)
    }

    pub fn step(&mut self) -> Result<bool, String> {
        let mut state = self.scheduler.state.lock().unwrap();
        if state.ready_queue.is_empty() {
            return Ok(false);
        }
        let mut process = state.ready_queue.pop_front().unwrap();
        if let Some(pending) = state.running_mailboxes.remove(&process.id) {
            process.mailbox.extend(pending);
        }
        drop(state);

        process.reductions = PROC_REDUCTIONS;
        let result = executor::run_turn(&self.scheduler.bytecode, &mut process, &self.scheduler);

        let mut state = self.scheduler.state.lock().unwrap();
        if let Some(pending) = state.running_mailboxes.remove(&process.id) {
            process.mailbox.extend(pending);
        }

        match result {
            ExecutionResult::Continue => {
                process.state = ProcessState::Running;
                state.ready_queue.push_back(process);
            }
            ExecutionResult::Wait(wait_state) => {
                if process.has_news(&wait_state.reason) {
                    process.state = ProcessState::Running;
                    state.ready_queue.push_back(process);
                } else {
                    let wait_id = state.next_wait_id;
                    state.next_wait_id += 1;
                    let pid = process.id;
                    let timeout = wait_state.timeout;

                    let mut ws = *wait_state;
                    ws.wait_id = wait_id;
                    process.state = ProcessState::Waiting(ws.clone());
                    state.waiting_processes.insert(pid, (process, ws));

                    if let Some(duration) = timeout {
                        let sched_clone = Arc::clone(&self.scheduler);
                        std::thread::spawn(move || {
                            std::thread::sleep(duration);
                            sched_clone.wake_timeout(pid, wait_id);
                        });
                    }
                }
            }
            ExecutionResult::Terminate => {
                process.state = ProcessState::Terminated;
                crate::lang::handle::end(process.id);
                state.active_processes = state.active_processes.saturating_sub(1);
                if let Some(observers) = state.process_monitors.remove(&process.id) {
                    for obs_pid in observers {
                        if let Some((mut obs_proc, obs_wait)) = state.waiting_processes.remove(&obs_pid) {
                            if let Some(dst_reg) = obs_wait.dst_reg {
                                let exit_val = process.entrypoint_return.clone().unwrap_or(Value::Nil);
                                if let Some(frame) = obs_proc.frame_stack.last_mut() {
                                    if dst_reg < frame.registers.len() {
                                        frame.registers[dst_reg] = exit_val;
                                    }
                                    frame.pc += 1;
                                }
                            }
                            obs_proc.state = ProcessState::Running;
                            state.ready_queue.push_back(obs_proc);
                        }
                    }
                }
            }
            ExecutionResult::Error(msg) => {
                process.state = ProcessState::Terminated;
                crate::lang::handle::end(process.id);
                state.active_processes = state.active_processes.saturating_sub(1);
                return Err(format!("Process {} error: {}", process.id, msg));
            }
        }
        Ok(true)
    }

    pub fn run(&mut self) -> Result<(), String> {
        let cpu_count = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let thread_count = cpu_count.max(2);

        let mut handles = Vec::with_capacity(thread_count);
        for _ in 0..thread_count {
            let sched = Arc::clone(&self.scheduler);
            handles.push(std::thread::spawn(move || {
                worker_loop(sched);
            }));
        }

        for h in handles {
            let _ = h.join();
        }

        let state = self.scheduler.state.lock().unwrap();
        if let Some(err) = &state.last_error {
            return Err(err.clone());
        }

        Ok(())
    }

    pub fn entrypoint_return(&self) -> Option<Value> {
        self.scheduler.state.lock().unwrap().entrypoint_return.clone()
    }
}
