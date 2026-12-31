use std::collections::VecDeque;
use std::time::Duration;
use crate::lang::types::Value;
use crate::native::{Activation, Stack};
use crate::vm::frame::Frame;

#[derive(Clone, Debug, PartialEq)]
pub enum WaitReason {
    AnyMessage,
    SelectiveMessage {
        tag: Option<String>,
        from_pid: Option<usize>,
    },
    ProcessExit {
        target_pid: usize,
    },
    NativeEvent {
        event_id: u64,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct WaitState {
    pub wait_id: u64,
    pub reason: WaitReason,
    pub timeout: Option<Duration>,
    pub dst_reg: Option<usize>,
    pub timeout_val: Option<Value>,
}

#[derive(Clone, PartialEq, Debug)]
pub enum ProcessState {
    Ready,
    Running,
    Waiting(WaitState),
    Terminated,
}

/// A native call that waits for the interpreted function `function`.
#[derive(Debug)]
pub(crate) struct Parked {
    pub call: Activation,
    pub depth: usize,
    pub function: usize,
}

#[derive(Debug)]
pub struct Process {
    pub id: usize,
    pub mailbox: VecDeque<Value>,
    pub frame_stack: Vec<Frame>,
    /// A native call in progress. It sits above every frame in `frame_stack`.
    pub native: Option<Activation>,
    /// Native calls that wait for an interpreted function they called, innermost last. Each one
    /// goes on when the frame stack is back to its `depth`.
    pub(crate) parked: Vec<Parked>,
    /// The stack of the last native call, kept until the turn ends in case there is another call.
    pub(crate) spare_stack: Option<Stack>,
    pub state: ProcessState,
    pub reductions: usize,
    pub entrypoint_return: Option<Value>,
}

impl Process {
    pub fn new(id: usize, reductions: usize) -> Self {
        Process {
            id,
            mailbox: VecDeque::new(),
            frame_stack: Vec::new(),
            native: None,
            parked: Vec::new(),
            spare_stack: None,
            state: ProcessState::Running,
            reductions,
            entrypoint_return: None,
        }
    }
}
