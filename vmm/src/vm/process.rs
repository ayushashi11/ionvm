use std::collections::VecDeque;
use std::time::Duration;
use crate::lang::types::Value;
use crate::native::{Activation, Stack};
use crate::vm::frame::Frame;

#[derive(Clone, Debug, PartialEq)]
pub enum WaitReason {
    AnyMessage,
    /// `recv_wait`: any new message wakes the process, which looks at it from its mark. A
    /// timeout sets `Scan::timed_out`, and `recv_wait` runs again.
    Scan,
    /// `signal_wait`, or a writer waiting for a busy cell: a firing wakes it (`lang::sync`). A
    /// message doesn't. The instruction runs again when it wakes.
    Signal,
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
    /// The selective receive in progress.
    pub scan: Scan,
    /// This process's own instance of each `static` it has read, made from the frozen template the
    /// first time. Changes to it last for the rest of the process and are seen by no other.
    pub statics: std::collections::HashMap<String, Value>,
    /// The signal this process is enlisted on while it waits in `signal_wait` or `cell_lock`.
    pub sync_wait: Option<u64>,
    /// The signals a `receive:` with `wait` arms is enlisted on, each with the tag of its arm.
    pub sig_tags: Vec<(u64, i64)>,
    /// This process's name in the table of signals: the VM and the pid.
    pub sync_id: usize,
}

/// Where a selective receive (`receive:` with arms) is in the mailbox. The model, with its proofs,
/// is IonReceive.lean: every message before `mark` fits none of the arms.
#[derive(Debug, Default, Clone)]
pub struct Scan {
    pub mark: usize,
    /// When an `after` arm runs, from the first wait on.
    pub deadline: Option<std::time::Instant>,
    pub timed_out: bool,
}

/// What `recv_wait` found.
pub enum ScanWait {
    /// There is a message at the mark to look at.
    Look,
    /// The `after` time is up. The scan is over; nothing was taken.
    TimedOut,
    /// Wait for a new message, for at most this long.
    Wait(Option<Duration>),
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
            scan: Scan::default(),
            statics: Default::default(),
            sync_wait: None,
            sig_tags: Vec::new(),
            sync_id: id,
        }
    }

    /// The process's instance of the static `name` of the program at `program`: the one it already
    /// has, or a deep copy of the template, kept from now on.
    pub fn static_instance(&mut self, program: usize, name: &str) -> Option<Value> {
        if let Some(value) = self.statics.get(name) {
            return Some(value.clone());
        }
        let value = crate::lang::statics::get(program, name)?;
        self.statics.insert(name.to_string(), value.clone());
        Some(value)
    }

    /// `recv_start`: look from the oldest message.
    pub fn recv_start(&mut self) {
        self.scan = Scan::default();
    }

    /// `recv_has`: is there a message at the mark?
    pub fn recv_has(&self) -> bool {
        self.scan.mark < self.mailbox.len()
    }

    /// `recv_peek`: the message at the mark. It stays in the mailbox.
    pub fn recv_peek(&self) -> Option<Value> {
        self.mailbox.get(self.scan.mark).cloned()
    }

    /// `recv_next`: the message at the mark fits no arm.
    pub fn recv_next(&mut self) {
        self.scan.mark = (self.scan.mark + 1).min(self.mailbox.len());
    }

    /// `recv_take`: the message at the mark fits an arm. Take it out; the others stay in order.
    pub fn recv_take(&mut self) -> Option<Value> {
        let message = self.mailbox.remove(self.scan.mark);
        self.scan = Scan::default();
        message
    }

    /// `recv_wait`, with the `after` time in milliseconds if there is one.
    pub fn recv_wait(&mut self, after: Option<i64>) -> ScanWait {
        self.pump_signals();
        if self.scan.timed_out {
            self.scan = Scan::default();
            return ScanWait::TimedOut;
        }
        if self.recv_has() {
            return ScanWait::Look;
        }
        let Some(after) = after else { return ScanWait::Wait(None) };
        let now = std::time::Instant::now();
        let deadline = *self.scan.deadline.get_or_insert(now + Duration::from_millis(after.max(0) as u64));
        if deadline <= now {
            self.scan = Scan::default();
            return ScanWait::TimedOut;
        }
        ScanWait::Wait(Some(deadline - now))
    }

    /// A firing that woke this process while it was in a `receive:` with `wait` arms becomes a
    /// message in its own mailbox, for the arm of that signal.
    pub fn pump_signals(&mut self) {
        if self.sig_tags.is_empty() {
            return;
        }
        while crate::lang::sync::has_woken(self.sync_id) {
            let Some((signal, payload)) = crate::lang::sync::take_woken(self.sync_id) else { break };
            match self.sig_tags.iter().find(|(id, _)| *id == signal) {
                Some((_, tag)) => self.mailbox.push_back(crate::lang::sync::signal_message(*tag, payload)),
                None => {
                    crate::lang::sync::fire(signal, payload);
                    break;
                }
            }
        }
    }

    /// The `receive:` is over: leave the signals. A firing that was turned into a message and not
    /// taken, or not turned into one yet, goes to the next waiter.
    pub fn leave_signals(&mut self) {
        let tags = std::mem::take(&mut self.sig_tags);
        for (signal, _) in &tags {
            crate::lang::sync::cancel(*signal, self.sync_id);
        }
        let mut at = 0;
        while at < self.mailbox.len() {
            match crate::lang::sync::signal_message_parts(&self.mailbox[at]) {
                Some((tag, payload)) => {
                    self.mailbox.remove(at);
                    if let Some((signal, _)) = tags.iter().find(|(_, t)| *t == tag) {
                        crate::lang::sync::fire(*signal, Some(payload).filter(|p| *p != Value::Nil));
                    }
                }
                None => at += 1,
            }
        }
        self.scan.mark = self.scan.mark.min(self.mailbox.len());
    }

    /// After a turn that ended in a wait: is there a message that the wait is for?
    pub fn has_news(&self, reason: &WaitReason) -> bool {
        match reason {
            WaitReason::Scan => self.recv_has() || (!self.sig_tags.is_empty() && crate::lang::sync::has_woken(self.sync_id)),
            WaitReason::Signal => crate::lang::sync::has_woken(self.sync_id),
            _ => !self.mailbox.is_empty(),
        }
    }
}
