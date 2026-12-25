//! The untyped builder: a tree of [`StateConfig`] values that
//! [`MachineDef::build`](crate::MachineDef::build) validates and flattens.
//!
//! It mirrors XState v6's machine config. Targets are strings resolved the way
//! v6 resolves them (`"sibling.child"`, `".child"`, `"#id"`). Implementations
//! (transition functions, entry/exit, guards, delays, actor sources) are opaque
//! [`FnId`]s that the caller numbers and stores itself; payloads such as `meta`
//! are opaque [`DataId`]s.

use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use crate::{DataId, FnId};

/// The kind of a state node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// No children.
    Atomic,
    /// Exactly one child is active; declares an initial transition.
    Compound,
    /// Every non-history child (region) is active.
    Parallel,
    /// Inert: takes no event transitions and starts no invokes.
    Final,
    /// A pseudo-state that restores the parent's last configuration.
    History(HistoryKind),
    /// An atomic pseudo-state whose only transition is an eventless function
    /// that must pick a target (v6 `type: 'choice'`).
    Choice,
}

/// Shallow or deep history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HistoryKind {
    /// Remembers the parent's active children.
    Shallow,
    /// Remembers the parent's active atomic descendants.
    Deep,
}

/// A timer delay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Delay {
    /// A delay known when the machine is built.
    Fixed(Duration),
    /// A delay computed when the timer is scheduled.
    Fn(FnId),
}

/// One transition, as written.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TransitionConfig {
    pub(crate) targets: Vec<String>,
    pub(crate) func: Option<FnId>,
    pub(crate) reenter: bool,
    pub(crate) guard: Option<FnId>,
    pub(crate) patch: Option<FnId>,
    pub(crate) input: Option<FnId>,
    pub(crate) meta: Option<DataId>,
}

impl TransitionConfig {
    /// A transition to one target.
    pub fn to(target: impl Into<String>) -> Self {
        Self::targets([target])
    }

    /// A transition to several targets (in different regions of a parallel state).
    pub fn targets<S: Into<String>>(targets: impl IntoIterator<Item = S>) -> Self {
        TransitionConfig {
            targets: targets.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    /// A transition with no target: it runs its content without changing state.
    pub fn targetless() -> Self {
        Self::default()
    }

    /// A transition function. It decides at runtime whether the transition is
    /// enabled and what it targets. It cannot be combined with static targets,
    /// `reenter` or a patch.
    pub fn func(f: FnId) -> Self {
        TransitionConfig {
            func: Some(f),
            ..Self::default()
        }
    }

    /// Exit and re-enter the domain instead of narrowing it (v6 `reenter`).
    pub fn reenter(mut self, reenter: bool) -> Self {
        self.reenter = reenter;
        self
    }

    /// A predicate checked before the body runs, such as a `matches` payload
    /// pattern or a guard.
    pub fn guard(mut self, guard: FnId) -> Self {
        self.guard = Some(guard);
        self
    }

    /// A context patch (v6 `context`).
    pub fn patch(mut self, patch: FnId) -> Self {
        self.patch = Some(patch);
        self
    }

    /// The input given to the entered targets (v6 `input`).
    pub fn input(mut self, input: FnId) -> Self {
        self.input = Some(input);
        self
    }

    /// Metadata.
    pub fn meta(mut self, meta: DataId) -> Self {
        self.meta = Some(meta);
        self
    }
}

impl From<&str> for TransitionConfig {
    fn from(target: &str) -> Self {
        Self::to(target)
    }
}

/// An invoked actor, as written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvokeConfig {
    pub(crate) src: FnId,
    pub(crate) id: Option<String>,
    pub(crate) input: Option<FnId>,
    pub(crate) registry_key: Option<String>,
    pub(crate) on_done: Vec<TransitionConfig>,
    pub(crate) on_error: Vec<TransitionConfig>,
    pub(crate) on_snapshot: Vec<TransitionConfig>,
    pub(crate) timeout: Option<Delay>,
    pub(crate) on_timeout: Vec<TransitionConfig>,
}

impl InvokeConfig {
    /// Invoke the actor source `src`.
    pub fn new(src: FnId) -> Self {
        InvokeConfig {
            src,
            id: None,
            input: None,
            registry_key: None,
            on_done: Vec::new(),
            on_error: Vec::new(),
            on_snapshot: Vec::new(),
            timeout: None,
            on_timeout: Vec::new(),
        }
    }

    /// The child's id. Defaults to `"{state id}:{index}"`.
    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// The child's input.
    pub fn input(mut self, input: FnId) -> Self {
        self.input = Some(input);
        self
    }

    /// The system registry key (v6 `registryKey`).
    pub fn registry_key(mut self, key: impl Into<String>) -> Self {
        self.registry_key = Some(key.into());
        self
    }

    /// Append an `onDone` transition.
    pub fn on_done(mut self, t: impl Into<TransitionConfig>) -> Self {
        self.on_done.push(t.into());
        self
    }

    /// Append an `onError` transition.
    pub fn on_error(mut self, t: impl Into<TransitionConfig>) -> Self {
        self.on_error.push(t.into());
        self
    }

    /// Append an `onSnapshot` transition.
    pub fn on_snapshot(mut self, t: impl Into<TransitionConfig>) -> Self {
        self.on_snapshot.push(t.into());
        self
    }

    /// Time the child out after `delay`. Requires an `onTimeout` transition.
    pub fn timeout(mut self, delay: Delay) -> Self {
        self.timeout = Some(delay);
        self
    }

    /// Append an `onTimeout` transition.
    pub fn on_timeout(mut self, t: impl Into<TransitionConfig>) -> Self {
        self.on_timeout.push(t.into());
        self
    }
}

/// One state node and its subtree, as written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateConfig {
    pub(crate) kind: Kind,
    pub(crate) id: Option<String>,
    pub(crate) states: Vec<(String, StateConfig)>,
    pub(crate) initial: Option<TransitionConfig>,
    pub(crate) history_target: Vec<String>,
    pub(crate) choice: Option<FnId>,
    pub(crate) entry: Option<FnId>,
    pub(crate) exit: Option<FnId>,
    pub(crate) output: Option<FnId>,
    pub(crate) on: Vec<(String, TransitionConfig)>,
    pub(crate) always: Vec<TransitionConfig>,
    pub(crate) after: Vec<(Delay, Vec<TransitionConfig>)>,
    pub(crate) timeout: Option<Delay>,
    pub(crate) on_timeout: Vec<TransitionConfig>,
    pub(crate) on_done: Vec<TransitionConfig>,
    pub(crate) on_error: Vec<TransitionConfig>,
    pub(crate) invokes: Vec<InvokeConfig>,
    pub(crate) tags: Vec<String>,
    pub(crate) meta: Option<DataId>,
}

impl StateConfig {
    /// A state of the given kind with nothing else set. Prefer the specific
    /// constructors, which set what each kind requires.
    pub fn new(kind: Kind) -> Self {
        StateConfig {
            kind,
            id: None,
            states: Vec::new(),
            initial: None,
            history_target: Vec::new(),
            choice: None,
            entry: None,
            exit: None,
            output: None,
            on: Vec::new(),
            always: Vec::new(),
            after: Vec::new(),
            timeout: None,
            on_timeout: Vec::new(),
            on_done: Vec::new(),
            on_error: Vec::new(),
            invokes: Vec::new(),
            tags: Vec::new(),
            meta: None,
        }
    }

    /// An atomic state.
    pub fn atomic() -> Self {
        Self::new(Kind::Atomic)
    }

    /// A compound state whose initial child has key `initial` (or is `"#id"`).
    pub fn compound(initial: impl Into<String>) -> Self {
        Self::new(Kind::Compound).initial(TransitionConfig::to(initial))
    }

    /// A parallel state.
    pub fn parallel() -> Self {
        Self::new(Kind::Parallel)
    }

    /// A final state.
    pub fn final_state() -> Self {
        Self::new(Kind::Final)
    }

    /// A history state. `target` is its default, a path relative to the
    /// parent; v6 requires one.
    pub fn history(kind: HistoryKind, target: impl Into<String>) -> Self {
        Self::history_targets(kind, [target])
    }

    /// A history state whose default has several targets.
    pub fn history_targets<S: Into<String>>(
        kind: HistoryKind,
        targets: impl IntoIterator<Item = S>,
    ) -> Self {
        let mut s = Self::new(Kind::History(kind));
        s.history_target = targets.into_iter().map(Into::into).collect();
        s
    }

    /// A choice state: `choice` is a transition function that must return a
    /// target. It becomes the state's only (eventless) transition.
    pub fn choice(choice: FnId) -> Self {
        let mut s = Self::new(Kind::Choice);
        s.choice = Some(choice);
        s
    }

    /// Add a child state. Children are numbered in the order they are added.
    pub fn state(mut self, key: impl Into<String>, child: StateConfig) -> Self {
        self.states.push((key.into(), child));
        self
    }

    /// The state's id, used by `#id` targets. Defaults to the dotted path
    /// prefixed by the machine id. On the root this is the machine id.
    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// The initial transition of a compound state: targets (child keys or
    /// `#id`s) or a function, plus optional input and meta.
    pub fn initial(mut self, initial: impl Into<TransitionConfig>) -> Self {
        self.initial = Some(initial.into());
        self
    }

    /// The entry function.
    pub fn entry(mut self, f: FnId) -> Self {
        self.entry = Some(f);
        self
    }

    /// The exit function.
    pub fn exit(mut self, f: FnId) -> Self {
        self.exit = Some(f);
        self
    }

    /// Output of a final state or of the root. Ignored elsewhere, as in v6.
    pub fn output(mut self, f: FnId) -> Self {
        self.output = Some(f);
        self
    }

    /// Append a transition for an event descriptor: an event name, `"*"`, or
    /// a prefix wildcard like `"user.*"`. Transitions for the same descriptor
    /// are tried in the order they were added.
    pub fn on(mut self, descriptor: impl Into<String>, t: impl Into<TransitionConfig>) -> Self {
        self.on.push((descriptor.into(), t.into()));
        self
    }

    /// Append an eventless transition.
    pub fn always(mut self, t: impl Into<TransitionConfig>) -> Self {
        self.always.push(t.into());
        self
    }

    /// Add a delayed transition: one timer, scheduled on entry.
    pub fn after(self, delay: Delay, t: impl Into<TransitionConfig>) -> Self {
        self.after_all(delay, [t.into()])
    }

    /// Add one timer with several candidate transitions (v6 `after: { d: [..] }`).
    pub fn after_all(
        mut self,
        delay: Delay,
        ts: impl IntoIterator<Item = TransitionConfig>,
    ) -> Self {
        self.after.push((delay, ts.into_iter().collect()));
        self
    }

    /// The state-level timeout (v6 `timeout`). Requires `on_timeout`.
    pub fn timeout(mut self, delay: Delay) -> Self {
        self.timeout = Some(delay);
        self
    }

    /// Append an `onTimeout` transition.
    pub fn on_timeout(mut self, t: impl Into<TransitionConfig>) -> Self {
        self.on_timeout.push(t.into());
        self
    }

    /// Append an `onDone` transition, taken when this state is done.
    pub fn on_done(mut self, t: impl Into<TransitionConfig>) -> Self {
        self.on_done.push(t.into());
        self
    }

    /// Append an `onError` transition, taken on any `xstate.error.*` event.
    pub fn on_error(mut self, t: impl Into<TransitionConfig>) -> Self {
        self.on_error.push(t.into());
        self
    }

    /// Add an invoked actor.
    pub fn invoke(mut self, invoke: InvokeConfig) -> Self {
        self.invokes.push(invoke);
        self
    }

    /// Add a tag.
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }

    /// Metadata.
    pub fn meta(mut self, meta: DataId) -> Self {
        self.meta = Some(meta);
        self
    }
}
