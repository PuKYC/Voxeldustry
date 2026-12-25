//! [`Snapshot`]: the state of one machine instance, and [`StateValue`].

use alloc::vec::Vec;
use core::fmt;

use plusthree_ir::{Kind, MachineDef, StateId, StateSet};

use crate::actor::{ActorId, Child};
use crate::builder::{StateKey, StateRef};
use crate::types::{ExecError, LogicalTimer, StateInput, Types};

/// Whether a machine instance still processes events.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Status {
    /// Processing events.
    Active,
    /// Reached a top-level final state. See [`Snapshot::output`].
    Done,
    /// An execution error was not recovered, or a child failed and nothing
    /// handled it. See [`Snapshot::error`].
    Error,
    /// Stopped by its parent or host ([`Machine::stop`](crate::Machine::stop)).
    Stopped,
}

/// The complete state of one machine instance (design §6.1). Plain data: it
/// holds no reference to its [`Machine`](crate::Machine).
pub struct Snapshot<T: Types> {
    pub(crate) status: Status,
    pub(crate) config: StateSet,
    pub(crate) context: T::Context,
    /// Sorted by history state.
    pub(crate) history: Vec<(StateId, StateSet)>,
    pub(crate) timers: Vec<LogicalTimer<T>>,
    pub(crate) output: Option<T::Output>,
    pub(crate) error: Option<ExecError<T::Error>>,
    pub(crate) next_seq: u32,
    /// Invoked and spawned children, in creation order.
    pub(crate) children: Vec<Child<T>>,
    /// The next generated id number per child source (v6 `_nextActorIds`).
    pub(crate) actor_ids: Vec<(alloc::sync::Arc<str>, u32)>,
    /// The inputs of active states (v6 `_stateInputs`), sorted by state.
    pub(crate) state_inputs: Vec<(StateId, StateInput)>,
}

impl<T: Types> Snapshot<T> {
    /// The children, in creation order (v6 `snapshot.children`).
    pub fn children(&self) -> &[Child<T>] {
        &self.children
    }

    /// The child with this id.
    pub fn child(&self, id: &str) -> Option<&Child<T>> {
        self.children.iter().find(|c| c.id.as_str() == id)
    }

    /// The next generated id number for each child source that has spawned
    /// a child without an id (v6 `_nextActorIds`).
    pub fn actor_ids(&self) -> impl Iterator<Item = (&str, u32)> {
        self.actor_ids.iter().map(|(s, n)| (&**s, *n))
    }

    /// Whether a child with this id exists.
    pub(crate) fn has_child(&self, id: &ActorId) -> bool {
        self.children.iter().any(|c| &c.id == id)
    }

    /// The input of active state `s`, if it was entered with one.
    pub fn state_input(&self, s: impl StateKey<T>) -> Option<&StateInput> {
        crate::args::input_of(&self.state_inputs, s.state_id())
    }

    /// The inputs of active states, in document order (v6 `_stateInputs`).
    pub fn state_inputs(&self) -> &[(StateId, StateInput)] {
        &self.state_inputs
    }

    /// The status.
    pub fn status(&self) -> Status {
        self.status
    }

    /// The active states, ancestors included.
    pub fn config(&self) -> &StateSet {
        &self.config
    }

    /// The context.
    pub fn context(&self) -> &T::Context {
        &self.context
    }

    /// The machine output, once [`Status::Done`].
    pub fn output(&self) -> Option<&T::Output> {
        self.output.as_ref()
    }

    /// The error, once [`Status::Error`].
    pub fn error(&self) -> Option<&ExecError<T::Error>> {
        self.error.as_ref()
    }

    /// The pending logical timers, in scheduling order.
    pub fn timers(&self) -> &[LogicalTimer<T>] {
        &self.timers
    }

    /// The recorded value of history state `h`.
    pub fn history(&self, h: StateId) -> Option<&StateSet> {
        self.history
            .binary_search_by_key(&h, |e| e.0)
            .ok()
            .map(|i| &self.history[i].1)
    }

    /// Every history state with a recorded value, ascending.
    pub fn histories(&self) -> impl Iterator<Item = (StateId, &StateSet)> {
        self.history.iter().map(|(h, v)| (*h, v))
    }

    /// Whether state `s` is active.
    pub fn matches(&self, s: impl StateKey<T>) -> bool {
        self.config.contains(s.state_id())
    }

    /// Whether an active state has the tag `name`. `def` is the
    /// definition of the machine this snapshot belongs to
    /// ([`Machine::def`](crate::Machine::def)).
    pub fn has_tag(&self, def: &MachineDef, name: &str) -> bool {
        def.tag_id(name)
            .is_some_and(|tag| self.config.iter().any(|s| def.tags(s).contains(&tag)))
    }

    /// The active child of the compound state `parent`; `None` when
    /// `parent` is inactive or not compound. Handles are constants, so the
    /// result works as a `match` scrutinee:
    /// `match snap.active_child(def, m::states::OPEN) { Some(m::states::open::EDIT) => .. }`.
    pub fn active_child(&self, def: &MachineDef, parent: impl StateKey<T>) -> Option<StateRef<T>> {
        let p = parent.state_id();
        if !self.config.contains(p) || def.kind(p) != Kind::Compound {
            return None;
        }
        self.active_children(def, p).next().map(StateRef::new)
    }

    /// The active atomic state, when exactly one is active: always for a
    /// machine without parallel states, and for one whose active parallel
    /// states have a single region. Use [`leaf_in`](Self::leaf_in) for one
    /// region of a parallel state, or [`leaves`](Self::leaves) for all.
    /// `None` when the machine has stopped or failed with an empty
    /// configuration.
    pub fn leaf(&self, def: &MachineDef) -> Option<StateRef<T>> {
        self.leaf_in(def, StateId::ROOT)
    }

    /// The active atomic state below `region` (or `region` itself when it is
    /// atomic), when exactly one is active there; `None` when `region` is
    /// inactive or holds an active parallel state with more than one region.
    pub fn leaf_in(&self, def: &MachineDef, region: impl StateKey<T>) -> Option<StateRef<T>> {
        let mut s = region.state_id();
        if !self.config.contains(s) {
            return None;
        }
        loop {
            match def.kind(s) {
                Kind::Compound | Kind::Parallel => {
                    let mut active = self.active_children(def, s);
                    s = active.next()?;
                    if active.next().is_some() {
                        return None;
                    }
                }
                _ => return Some(StateRef::new(s)),
            }
        }
    }

    /// The active atomic states in document order: one per active region.
    pub fn leaves<'s>(&'s self, def: &'s MachineDef) -> impl Iterator<Item = StateRef<T>> + 's {
        self.config
            .iter()
            .filter(|&s| def.is_atomic(s))
            .map(StateRef::new)
    }

    fn active_children<'s>(
        &'s self,
        def: &'s MachineDef,
        s: StateId,
    ) -> impl Iterator<Item = StateId> + 's {
        def.children(s)
            .iter()
            .copied()
            .filter(|&c| self.config.contains(c))
    }

    /// The v6 StateValue of the configuration.
    pub fn value<'d>(&self, def: &'d MachineDef) -> StateValue<'d> {
        value_of(def, &self.config, StateId::ROOT)
    }
}

fn value_of<'d>(def: &'d MachineDef, config: &StateSet, s: StateId) -> StateValue<'d> {
    let mut active = def
        .children(s)
        .iter()
        .copied()
        .filter(|&c| config.contains(c));
    if def.kind(s) == Kind::Compound {
        match active.next() {
            Some(c) if def.is_atomic(c) => return StateValue::Leaf(def.key(c)),
            Some(c) => return StateValue::Map(alloc::vec![(def.key(c), value_of(def, config, c))]),
            None => return StateValue::Map(Vec::new()),
        }
    }
    StateValue::Map(
        active
            .map(|c| (def.key(c), value_of(def, config, c)))
            .collect(),
    )
}

/// A v6 StateValue: the key of the active atomic child of a compound state,
/// or a map from child keys to their values. Keys are in document order.
#[derive(Clone, PartialEq, Eq)]
pub enum StateValue<'d> {
    /// The active atomic child of a compound state.
    Leaf(&'d str),
    /// Child keys and their values.
    Map(Vec<(&'d str, StateValue<'d>)>),
}

impl fmt::Debug for StateValue<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StateValue::Leaf(k) => fmt::Debug::fmt(k, f),
            StateValue::Map(m) => f
                .debug_map()
                .entries(m.iter().map(|(k, v)| (k, v)))
                .finish(),
        }
    }
}

impl<T: Types> Clone for Snapshot<T>
where
    T::Error: Clone,
{
    fn clone(&self) -> Self {
        Snapshot {
            status: self.status,
            config: self.config.clone(),
            context: self.context.clone(),
            history: self.history.clone(),
            timers: self.timers.clone(),
            output: self.output.clone(),
            error: self.error.clone(),
            next_seq: self.next_seq,
            children: self.children.clone(),
            actor_ids: self.actor_ids.clone(),
            state_inputs: self.state_inputs.clone(),
        }
    }
}

impl<T: Types> fmt::Debug for Snapshot<T>
where
    T::Context: fmt::Debug,
    T::Event: fmt::Debug,
    T::Output: fmt::Debug,
    T::Error: fmt::Debug,
    T::Children: fmt::Debug,
    crate::types::Message<T>: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Snapshot")
            .field("status", &self.status)
            .field("config", &self.config)
            .field("context", &self.context)
            .field("history", &self.history)
            .field("timers", &self.timers)
            .field("output", &self.output)
            .field("error", &self.error)
            .field("children", &self.children)
            .finish()
    }
}
