//! [`Effect`]s, the reusable [`Effects`] buffer, and the [`Observer`] hook.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::fmt;
use core::ops::Range;

use plusthree_ir::{StateId, StateSet, TransitionId};

use crate::actor::{ActorId, Child, Target};
use crate::args::{Op, Patch, TargetList};
use crate::snapshot::Snapshot;
use crate::types::{Envelope, LogRecord, LogicalTimer, Message, StateInput, TimerKey, Types};

/// Something the host must do, returned as data (design §6.4).
#[non_exhaustive]
pub enum Effect<T: Types> {
    /// A user action.
    Action(T::Effect),
    /// An emitted event.
    Emit(T::Emitted),
    /// A log record (`enq.log`, JSON `@xstate.log`).
    Log(LogRecord),
    /// Start a timer. The same timer is stored in the snapshot; when it is due
    /// the host passes its key to [`Machine::fire`](crate::Machine::fire).
    /// Scheduling a key that is pending replaces it.
    Schedule(LogicalTimer<T>),
    /// Stop the timer with this key, if it is pending.
    Cancel(TimerKey),
    /// Create a child: an invoke of an entered state, or `enq.spawn`. The
    /// child is in the snapshot from now on, but the host starts it only on
    /// [`Effect::Start`] at the end of the macrostep.
    Spawn(Child<T>),
    /// Start a child created in this macrostep. A child stopped later in the
    /// same macrostep gets no start (D17).
    Start(ActorId),
    /// Stop a child: its invoking state exited, `enq.stop`, or this machine
    /// completed, failed or was stopped.
    Stop(ActorId),
    /// Deliver an event to another actor (or to this machine's mailbox).
    SendTo {
        /// The target.
        to: Target,
        /// The event.
        event: Message<T>,
    },
    /// A send whose target does not exist: an unknown child, the parent of a
    /// root, or an unregistered key (v6 `missingTarget`).
    DeadLetter {
        /// The target that was not found.
        to: Target,
        /// The event.
        event: Message<T>,
    },
}

impl<T: Types> fmt::Debug for Effect<T>
where
    T::Effect: fmt::Debug,
    T::Emitted: fmt::Debug,
    T::Event: fmt::Debug,
    T::Children: fmt::Debug,
    Message<T>: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Effect::Action(a) => f.debug_tuple("Action").field(a).finish(),
            Effect::Emit(e) => f.debug_tuple("Emit").field(e).finish(),
            Effect::Log(r) => f.debug_tuple("Log").field(r).finish(),
            Effect::Schedule(t) => f.debug_tuple("Schedule").field(t).finish(),
            Effect::Cancel(k) => f.debug_tuple("Cancel").field(k).finish(),
            Effect::Spawn(c) => f.debug_tuple("Spawn").field(c).finish(),
            Effect::Start(id) => f.debug_tuple("Start").field(id).finish(),
            Effect::Stop(id) => f.debug_tuple("Stop").field(id).finish(),
            Effect::SendTo { to, event } => f
                .debug_struct("SendTo")
                .field("to", to)
                .field("event", event)
                .finish(),
            Effect::DeadLetter { to, event } => f
                .debug_struct("DeadLetter")
                .field("to", to)
                .field("event", event)
                .finish(),
        }
    }
}

/// The caller's effects buffer, reused across events. [`Machine::initial`],
/// [`Machine::step`] and [`Machine::fire`] clear it before writing, so it
/// holds only the latest call's effects, and a caller that ignores them
/// need not drain it. It also holds the kernel's scratch space, so a
/// steady-state step allocates nothing.
///
/// [`Machine::initial`]: crate::Machine::initial
/// [`Machine::step`]: crate::Machine::step
/// [`Machine::fire`]: crate::Machine::fire
pub struct Effects<T: Types> {
    pub(crate) list: Vec<Effect<T>>,
    pub(crate) scratch: Scratch<T>,
}

impl<T: Types> Default for Effects<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Types> Effects<T> {
    /// An empty buffer.
    pub fn new() -> Self {
        Effects {
            list: Vec::new(),
            scratch: Scratch::default(),
        }
    }

    /// The effects of the last macrostep, in execution order.
    pub fn as_slice(&self) -> &[Effect<T>] {
        &self.list
    }

    /// Iterate over the effects.
    pub fn iter(&self) -> core::slice::Iter<'_, Effect<T>> {
        self.list.iter()
    }

    /// Take the effects out, keeping the buffer.
    pub fn drain(&mut self) -> alloc::vec::Drain<'_, Effect<T>> {
        self.list.drain(..)
    }

    /// The number of effects.
    pub fn len(&self) -> usize {
        self.list.len()
    }

    /// Whether there are no effects.
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }
}

impl<'a, T: Types> IntoIterator for &'a Effects<T> {
    type Item = &'a Effect<T>;
    type IntoIter = core::slice::Iter<'a, Effect<T>>;

    fn into_iter(self) -> Self::IntoIter {
        self.list.iter()
    }
}

/// A transition taken in a microstep.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Taken {
    /// The transition.
    pub transition: TransitionId,
    /// Its resolved targets (a history state appears as itself).
    pub targets: TargetList,
    /// Its `reenter` flag.
    pub reenter: bool,
}

/// Where a microstep came from (the trace vocabulary of `conformance/`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MicrostepKind {
    /// Entering the initial configuration.
    Init,
    /// Selection for the external event.
    Event,
    /// Consuming a fired timer.
    Timer,
    /// Selection for `xstate.error.execution` in a recovered macrostep.
    Error,
    /// Eventless transitions.
    Eventless,
    /// An event from the internal queue.
    Internal,
    /// The machine was stopped by its parent or host (`xstate.stop`): it
    /// stops its children and cancels its timers, and runs no exit functions.
    Stop,
}

/// One microstep, as reported to an [`Observer`].
#[non_exhaustive]
pub struct Microstep<'a, T: Types> {
    /// Its kind.
    pub kind: MicrostepKind,
    /// The event dequeued for selection (`Event`, `Error`, `Internal`).
    pub event: Option<&'a Envelope<T>>,
    /// The transitions taken, in selection order.
    pub transitions: &'a [Taken],
    /// The states exited. Exit order is descending.
    pub exited: &'a StateSet,
    /// The states entered. Entry order is ascending.
    pub entered: &'a StateSet,
    /// When the microstep completed the machine: the states whose exit
    /// functions then ran (descending).
    pub exited_on_done: Option<&'a StateSet>,
    /// The effects of this microstep.
    pub effects: &'a [Effect<T>],
    /// The snapshot after the microstep.
    pub snapshot: &'a Snapshot<T>,
}

/// A hook called for every microstep (design §6.2). `()` is the no-op
/// observer and compiles away.
pub trait Observer<T: Types> {
    /// Set to `false` to skip collecting [`Microstep`] data.
    const ENABLED: bool = true;

    /// A microstep finished.
    fn microstep(&mut self, step: &Microstep<'_, T>);

    /// The macrostep failed: discard the microsteps reported since it began.
    /// A recovering rerun follows with an [`MicrostepKind::Error`] microstep.
    fn aborted(&mut self) {}
}

impl<T: Types> Observer<T> for () {
    const ENABLED: bool = false;
    #[inline]
    fn microstep(&mut self, _: &Microstep<'_, T>) {}
}

/// An observer that may be absent, such as an optional inspector, so one
/// `step_with` covers both. `None` ignores the microsteps; to skip
/// collecting them as well, step with `()` instead.
impl<T: Types, O: Observer<T>> Observer<T> for Option<O> {
    const ENABLED: bool = O::ENABLED;
    #[inline]
    fn microstep(&mut self, step: &Microstep<'_, T>) {
        if let Some(o) = self {
            o.microstep(step);
        }
    }

    #[inline]
    fn aborted(&mut self) {
        if let Some(o) = self {
            o.aborted();
        }
    }
}

/// A selected transition's evaluation.
pub(crate) struct Sel<T: Types> {
    pub(crate) patch: Option<Patch<T>>,
    /// Enqueued operations in `Scratch::ops`.
    pub(crate) ops: Range<usize>,
    pub(crate) domain: Option<StateId>,
    pub(crate) exit: Range<u32>,
    /// Whether the content (function or static patch) has been evaluated.
    pub(crate) evaluated: bool,
}

/// One evaluation of a function initial in the current microstep (v6
/// caches it per microstep): its targets decide the entry set, and its
/// content runs when its state is entered.
pub(crate) struct InitialRun<T: Types> {
    pub(crate) state: StateId,
    pub(crate) targets: TargetList,
    pub(crate) patch: Option<Patch<T>>,
    pub(crate) input: Option<StateInput>,
    /// Enqueued operations in `Scratch::ops`.
    pub(crate) ops: Range<usize>,
}

/// Undo records for history values and state inputs: the old value of a
/// state's entry, `None` when it had none.
pub(crate) enum Undo {
    History(StateId, Option<StateSet>),
    Input(StateId, Option<StateInput>),
}

/// Undo records for timers.
pub(crate) enum TimerUndo<T: Types> {
    Inserted,
    Replaced(usize, LogicalTimer<T>),
    Removed(usize, LogicalTimer<T>),
}

/// Undo records for children.
pub(crate) enum ChildUndo<T: Types> {
    Inserted,
    Removed(usize, Child<T>),
}

/// The rollback journal of one macrostep (design §6.3).
pub(crate) struct Journal<T: Types> {
    pub(crate) children: Vec<ChildUndo<T>>,
    /// The per-source id counters before their first change.
    pub(crate) actor_ids: Option<Vec<(alloc::sync::Arc<str>, u32)>>,
    pub(crate) config: StateSet,
    pub(crate) context: Vec<Patch<T>>,
    /// History values and state inputs before they changed, newest last.
    pub(crate) history: Vec<Undo>,
    pub(crate) timers: Vec<TimerUndo<T>>,
    pub(crate) next_seq: u32,
}

impl<T: Types> Default for Journal<T> {
    fn default() -> Self {
        Journal {
            children: Vec::new(),
            actor_ids: None,
            config: StateSet::new(),
            context: Vec::new(),
            history: Vec::new(),
            timers: Vec::new(),
            next_seq: 0,
        }
    }
}

/// Reusable kernel buffers.
pub(crate) struct Scratch<T: Types> {
    pub(crate) ops: Vec<Op<T>>,
    pub(crate) queue: VecDeque<Envelope<T>>,
    pub(crate) taken: Vec<Taken>,
    pub(crate) sel: Vec<Sel<T>>,
    /// The inputs of selected transitions that have one, kept apart from
    /// `sel` so that clearing a selection drops nothing.
    pub(crate) inputs: Vec<(TransitionId, StateInput)>,
    /// Function transitions evaluated as disabled in this selection.
    pub(crate) disabled: Vec<TransitionId>,
    /// Selection: states waiting for their descendants, with the number of
    /// transitions taken when they were reached.
    pub(crate) pending: Vec<(StateId, usize)>,
    pub(crate) ir: plusthree_ir::Scratch,
    pub(crate) exit: StateSet,
    pub(crate) enter: StateSet,
    pub(crate) default_entry: StateSet,
    pub(crate) completed: StateSet,
    pub(crate) done_exit: StateSet,
    pub(crate) recorded: Vec<(StateId, StateSet)>,
    pub(crate) initials: Vec<InitialRun<T>>,
    pub(crate) journal: Journal<T>,
    /// Whether a microstep of this macrostep exited or entered a state.
    pub(crate) moved: bool,
    /// The error event of a recovering rerun.
    pub(crate) held: Option<Envelope<T>>,
    /// Children spawned in this macrostep and not stopped since, to start
    /// at its end.
    pub(crate) starts: Vec<ActorId>,
}

impl<T: Types> Default for Scratch<T> {
    fn default() -> Self {
        Scratch {
            ops: Vec::new(),
            queue: VecDeque::new(),
            taken: Vec::new(),
            sel: Vec::new(),
            inputs: Vec::new(),
            disabled: Vec::new(),
            pending: Vec::new(),
            ir: plusthree_ir::Scratch::default(),
            exit: StateSet::new(),
            enter: StateSet::new(),
            default_entry: StateSet::new(),
            completed: StateSet::new(),
            done_exit: StateSet::new(),
            recorded: Vec::new(),
            initials: Vec::new(),
            journal: Journal::default(),
            moved: false,
            held: None,
            starts: Vec::new(),
        }
    }
}
