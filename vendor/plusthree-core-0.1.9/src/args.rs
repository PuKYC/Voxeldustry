//! What user functions receive ([`Args`], [`Enq`]) and return ([`Transition`]).

use alloc::vec::Vec;
use core::time::Duration;

use plusthree_ir::{MachineDef, StateId, StateSet};

use crate::actor::{ActorEnv, ActorId, Child, SpawnOptions, Target};
use crate::builder::StateKey;
use crate::types::{
    ChildOutput, ChildSnapshot, Context, Envelope, LogRecord, Message, StateInput, TimerName, Types,
};

/// A context patch of `T`.
pub type Patch<T> = <<T as Types>::Context as Context>::Patch;

/// The arguments of every user function (design §5.2).
#[non_exhaustive]
pub struct Args<'a, T: Types> {
    /// The context. Transition functions, guards and transition content see
    /// the context from before the microstep; entry and exit functions see it
    /// with the patches applied so far.
    pub context: &'a T::Context,
    /// The event being processed.
    pub event: &'a Envelope<T>,
    /// The state the function belongs to (the transition's source, or the
    /// state being entered or exited).
    pub source: StateId,
    /// The machine definition.
    pub def: &'a MachineDef,
    /// The active configuration, ancestors included.
    pub config: &'a StateSet,
    /// The children (v6 `children`), as of the same moment as `context`.
    pub children: &'a [Child<T>],
    /// The state inputs, as of the same moment as `context`; see
    /// [`input`](Self::input).
    pub(crate) inputs: &'a [(StateId, StateInput)],
}

/// The input of state `s` in a snapshot's sorted input list.
#[inline]
pub(crate) fn input_of(inputs: &[(StateId, StateInput)], s: StateId) -> Option<&StateInput> {
    if inputs.is_empty() {
        return None;
    }
    inputs
        .binary_search_by_key(&s, |e| e.0)
        .ok()
        .map(|i| &inputs[i].1)
}

impl<T: Types> Args<'_, T> {
    /// The input of [`source`](Self::source) (v6 `input`), as of the same
    /// moment as `context`: guards and transitions see the source's input
    /// from before the microstep, exit functions the input the state had,
    /// entry functions, delays and outputs the input it was entered with.
    /// Read a typed value with `a.input().and_then(|i| i.get::<V>())`.
    pub fn input(&self) -> Option<&StateInput> {
        input_of(self.inputs, self.source)
    }

    /// The output of the child whose `xstate.done.actor` event is being
    /// handled, if it has one: what an `onDone` handler reads.
    pub fn actor_output(&self) -> Option<&ChildOutput<T>> {
        match self.event {
            Envelope::DoneActor { output, .. } => output.as_ref(),
            _ => None,
        }
    }

    /// The error of the child whose `xstate.error.actor` event is being
    /// handled: what an `onError` handler of an invoke reads.
    pub fn actor_error(&self) -> Option<&T::Error> {
        match self.event {
            Envelope::ErrorActor { error, .. } => Some(error),
            _ => None,
        }
    }

    /// The snapshot of the child whose `xstate.snapshot.actor` event is
    /// being handled: what an `onSnapshot` handler reads.
    pub fn actor_snapshot(&self) -> Option<&ChildSnapshot<T>> {
        match self.event {
            Envelope::SnapshotActor { snapshot, .. } => Some(snapshot),
            _ => None,
        }
    }

    /// The child with this id.
    pub fn child(&self, id: &str) -> Option<&Child<T>> {
        self.children.iter().find(|c| c.id.as_str() == id)
    }

    /// Whether state `s` is active, as [`Snapshot::matches`](crate::Snapshot::matches)
    /// answers for a snapshot: `a.matches(reader::states::open::SETTLING)`.
    /// Transition functions and guards see the configuration from before the
    /// microstep.
    pub fn matches(&self, s: impl StateKey<T>) -> bool {
        self.config.contains(s.state_id())
    }

    /// Resolve a target string relative to [`source`](Self::source), as v6
    /// `resolveTarget` does (`"sibling"`, `".child"`, `"#id"`).
    pub fn resolve(&self, target: &str) -> Option<StateId> {
        self.def.resolve_target(self.source, target)
    }
}

/// An operation enqueued by user code, resolved by the kernel.
pub(crate) enum Op<T: Types> {
    Nop,
    Action(T::Effect),
    Emit(T::Emitted),
    Log(LogRecord),
    Raise(T::Event),
    RaiseAfter {
        event: T::Event,
        delay: Duration,
        id: Option<TimerName>,
    },
    Cancel(TimerName),
    /// `found`: whether the target existed when the send was enqueued, as
    /// v6 resolves the target ref then.
    SendTo {
        to: Target,
        event: Message<T>,
        delay: Option<(Duration, Option<TimerName>)>,
        found: bool,
    },
    Spawn(T::Children, SpawnOptions),
    Stop(ActorId),
}

/// The effect queue handed to user functions (v6 `enq`).
pub struct Enq<'a, T: Types> {
    pub(crate) ops: &'a mut Vec<Op<T>>,
    pub(crate) children: &'a [Child<T>],
    pub(crate) env: &'a dyn ActorEnv,
}

impl<T: Types> Enq<'_, T> {
    /// Enqueue a user action for the host to execute.
    pub fn action(&mut self, effect: T::Effect) {
        self.ops.push(Op::Action(effect));
    }

    /// Emit an event to the host's listeners.
    pub fn emit(&mut self, event: T::Emitted) {
        self.ops.push(Op::Emit(event));
    }

    /// Log `value` (v6 `log`): the host gets it as [`Effect::Log`](crate::Effect::Log),
    /// in order with the other effects.
    pub fn log(&mut self, value: impl core::any::Any + core::fmt::Debug + Send + Sync) {
        self.ops.push(Op::Log(LogRecord::new(value)));
    }

    /// Raise an event on the internal queue.
    pub fn raise(&mut self, event: T::Event) {
        self.ops.push(Op::Raise(event));
    }

    /// Schedule `event` to be raised after `delay` (a logical timer). With an
    /// `id`, scheduling again replaces the pending timer and
    /// [`cancel`](Self::cancel) can remove it.
    pub fn raise_after(&mut self, event: T::Event, delay: Duration, id: Option<TimerName>) {
        self.ops.push(Op::RaiseAfter { event, delay, id });
    }

    /// Cancel the delayed raise with this id.
    pub fn cancel(&mut self, id: impl Into<TimerName>) {
        self.ops.push(Op::Cancel(id.into()));
    }

    /// Send `event` to another actor. A target that does not exist now (an
    /// unknown child, the parent of a root, an unregistered key) becomes an
    /// [`Effect::DeadLetter`](crate::Effect::DeadLetter).
    pub fn send_to(&mut self, to: Target, event: Message<T>) {
        self.push_send(to, event, None);
    }

    /// Send `event` after `delay` (a logical timer of this machine). With an
    /// `id`, scheduling again replaces it and [`cancel`](Self::cancel)
    /// removes it.
    pub fn send_to_after(
        &mut self,
        to: Target,
        event: Message<T>,
        delay: Duration,
        id: Option<TimerName>,
    ) {
        self.push_send(to, event, Some((delay, id)));
    }

    fn push_send(
        &mut self,
        to: Target,
        event: Message<T>,
        delay: Option<(Duration, Option<TimerName>)>,
    ) {
        // v6 creates a spawned child's ref when `spawn` is enqueued, so a
        // send after it in the same action list reaches it.
        let spawned = |f: &dyn Fn(&SpawnOptions) -> bool| {
            self.ops
                .iter()
                .any(|op| matches!(op, Op::Spawn(_, o) if f(o)))
        };
        let found = match &to {
            Target::Child(id) => {
                self.children.iter().any(|c| &c.id == id) || spawned(&|o| o.id.as_ref() == Some(id))
            }
            Target::Parent => self.env.has_parent(),
            Target::Myself => true,
            Target::System(key) => {
                self.env.is_registered(key) || spawned(&|o| o.registry_key.as_ref() == Some(key))
            }
        };
        self.ops.push(Op::SendTo {
            to,
            event,
            delay,
            found,
        });
    }

    /// Spawn a child from `src`. It starts at the end of the macrostep.
    pub fn spawn(&mut self, src: T::Children, options: SpawnOptions) {
        self.ops.push(Op::Spawn(src, options));
    }

    /// Stop the child with this id; nothing if there is none.
    pub fn stop(&mut self, id: impl Into<ActorId>) {
        self.ops.push(Op::Stop(id.into()));
    }

    /// Whether anything was enqueued.
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }
}

/// Targets of a transition; up to three are stored inline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetList {
    repr: TargetRepr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TargetRepr {
    Inline([StateId; 3], u8),
    Heap(Vec<StateId>),
}

impl Default for TargetList {
    fn default() -> Self {
        TargetList {
            repr: TargetRepr::Inline([StateId::ROOT; 3], 0),
        }
    }
}

impl TargetList {
    /// No targets.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a target.
    pub fn push(&mut self, s: StateId) {
        match &mut self.repr {
            TargetRepr::Inline(a, n) if (*n as usize) < a.len() => {
                a[*n as usize] = s;
                *n += 1;
            }
            TargetRepr::Inline(a, n) => {
                let mut v = Vec::with_capacity(*n as usize + 1);
                v.extend_from_slice(&a[..*n as usize]);
                v.push(s);
                self.repr = TargetRepr::Heap(v);
            }
            TargetRepr::Heap(v) => v.push(s),
        }
    }

    /// Whether there are no targets.
    #[inline]
    pub fn is_empty(&self) -> bool {
        match &self.repr {
            TargetRepr::Inline(_, n) => *n == 0,
            TargetRepr::Heap(v) => v.is_empty(),
        }
    }

    /// The targets.
    #[inline]
    pub fn as_slice(&self) -> &[StateId] {
        match &self.repr {
            TargetRepr::Inline(a, n) => &a[..*n as usize],
            TargetRepr::Heap(v) => v,
        }
    }

    #[inline(always)]
    pub(crate) fn set(&mut self, targets: &[StateId]) {
        if targets.len() <= 3 {
            let r = StateId::ROOT;
            let a = match *targets {
                [] => [r, r, r],
                [x] => [x, r, r],
                [x, y] => [x, y, r],
                [x, y, z] => [x, y, z],
                _ => unreachable!(),
            };
            self.repr = TargetRepr::Inline(a, targets.len() as u8);
        } else {
            self.repr = TargetRepr::Heap(targets.to_vec());
        }
    }
}

impl FromIterator<StateId> for TargetList {
    fn from_iter<I: IntoIterator<Item = StateId>>(iter: I) -> Self {
        let mut t = TargetList::new();
        for s in iter {
            t.push(s);
        }
        t
    }
}

/// The result of a transition function: where to go and what to patch.
pub struct Transition<T: Types> {
    pub(crate) targets: TargetList,
    pub(crate) patch: Option<Patch<T>>,
    pub(crate) reenter: Option<bool>,
    pub(crate) input: Option<StateInput>,
}

impl<T: Types> Transition<T> {
    /// A targetless transition: it runs its content without changing state.
    pub fn stay() -> Self {
        Transition {
            targets: TargetList::new(),
            patch: None,
            reenter: None,
            input: None,
        }
    }

    /// Give the targets this transition enters an input (v6 `input`), read
    /// as [`Args::input`] by their functions while they stay active. On a
    /// function initial it is the input of the child it enters.
    pub fn input(self, value: impl core::any::Any + core::fmt::Debug + Send + Sync) -> Self {
        self.with_input(StateInput::new(value))
    }

    /// [`input`](Self::input) with an already wrapped value.
    pub fn with_input(mut self, input: StateInput) -> Self {
        self.input = Some(input);
        self
    }

    /// A transition to `target`.
    pub fn to(target: impl StateKey<T>) -> Self {
        let mut t = Self::stay();
        t.targets.push(target.state_id());
        t
    }

    /// A transition to several targets (in different parallel regions).
    pub fn to_all<K: StateKey<T>>(targets: impl IntoIterator<Item = K>) -> Self {
        let mut t = Self::stay();
        t.targets = targets.into_iter().map(|k| k.state_id()).collect();
        t
    }

    /// Add a context patch built from the empty patch, as in
    /// `.patch(|p| p.count(n))`.
    pub fn patch(mut self, f: impl FnOnce(Patch<T>) -> Patch<T>) -> Self
    where
        Patch<T>: Default,
    {
        self.patch = Some(f(Default::default()));
        self
    }

    /// Add a context patch given by value.
    pub fn with_patch(mut self, patch: Patch<T>) -> Self {
        self.patch = Some(patch);
        self
    }

    /// Set v6 `reenter`.
    pub fn reenter(mut self, reenter: bool) -> Self {
        self.reenter = Some(reenter);
        self
    }

    /// The targets.
    pub fn targets(&self) -> &[StateId] {
        self.targets.as_slice()
    }
}
