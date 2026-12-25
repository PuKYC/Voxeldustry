//! [`SnapshotParts`]: a snapshot taken apart, and checked reassembly. This
//! is the kernel's half of persistence: a persisted format (such as
//! `plusthree-json`'s v6 persisted snapshot) converts to and from parts.

use alloc::vec::Vec;
use core::fmt;

use plusthree_ir::{Kind, MachineDef, StateId, StateSet, TimerId};

use crate::actor::{ActorId, Child};
use crate::snapshot::{Snapshot, Status};
use crate::types::{ExecError, LogicalTimer, StateInput, TimerKey, Types};
use alloc::sync::Arc;

/// The fields of a [`Snapshot`], for building one from persisted data with
/// [`Snapshot::from_parts`] or taking one apart with
/// [`Snapshot::into_parts`].
///
/// Create it with [`SnapshotParts::new`] and set the other fields; it is
/// `#[non_exhaustive]` so that fields can be added (children, M4).
#[non_exhaustive]
pub struct SnapshotParts<T: Types> {
    /// The status.
    pub status: Status,
    /// The active states, ancestors included.
    pub config: StateSet,
    /// The context.
    pub context: T::Context,
    /// Recorded history values, in any order.
    pub history: Vec<(StateId, StateSet)>,
    /// Pending logical timers, in scheduling order.
    pub timers: Vec<LogicalTimer<T>>,
    /// The machine output.
    pub output: Option<T::Output>,
    /// The error.
    pub error: Option<ExecError<T::Error>>,
    /// The sequence number of the next delayed raise without an id (v6
    /// `nextTimerId`).
    pub next_seq: u32,
    /// Invoked and spawned children, in creation order.
    pub children: Vec<Child<T>>,
    /// The next generated id number per child source (v6 `_nextActorIds`).
    pub actor_ids: Vec<(Arc<str>, u32)>,
    /// The inputs of active states (v6 `_stateInputs`), in any order.
    pub state_inputs: Vec<(StateId, StateInput)>,
}

impl<T: Types> SnapshotParts<T> {
    /// Active parts with no history, timers, output or error.
    pub fn new(config: StateSet, context: T::Context) -> Self {
        SnapshotParts {
            status: Status::Active,
            config,
            context,
            history: Vec::new(),
            timers: Vec::new(),
            output: None,
            error: None,
            next_seq: 0,
            children: Vec::new(),
            actor_ids: Vec::new(),
            state_inputs: Vec::new(),
        }
    }
}

/// Why [`Snapshot::from_parts`] rejected the parts. States are reported by
/// [`StateId`]; the caller knows how it named them.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PartsError {
    /// A state id past the end of the machine.
    UnknownState(StateId),
    /// The configuration is not a valid v6 configuration at this state: an
    /// active state whose parent is inactive, a compound state without
    /// exactly one active child, a parallel state with an inactive region, or
    /// an active history or choice state.
    InvalidConfig(StateId),
    /// The configuration is empty although the status is not
    /// [`Status::Error`] (only an initial error, D20, leaves it empty).
    EmptyConfig,
    /// A history entry for a state that is not a history state, or that
    /// remembers states outside its parent.
    InvalidHistory(StateId),
    /// A built-in timer that does not exist or whose state is inactive.
    InvalidTimer(TimerId),
    /// An anonymous delayed raise numbered at or past `next_seq`.
    InvalidSeq(u32),
    /// Two timers with the same key.
    DuplicateTimer(TimerKey),
    /// Two children with the same id.
    DuplicateChild(ActorId),
    /// A child of an invoke that does not exist, or whose state is inactive.
    InvalidChild(ActorId),
    /// An input for a state that is inactive, or two inputs for one state.
    InvalidStateInput(StateId),
}

impl fmt::Display for PartsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PartsError::UnknownState(s) => write!(f, "unknown state {}", s.0),
            PartsError::InvalidConfig(s) => write!(f, "invalid configuration at state {}", s.0),
            PartsError::EmptyConfig => f.write_str("empty configuration"),
            PartsError::InvalidHistory(s) => write!(f, "invalid history value for state {}", s.0),
            PartsError::InvalidTimer(t) => write!(f, "timer {} is not pending", t.0),
            PartsError::InvalidSeq(n) => write!(f, "timer seq {n} is not below next_seq"),
            PartsError::DuplicateTimer(k) => write!(f, "duplicate timer {k:?}"),
            PartsError::DuplicateChild(id) => write!(f, "duplicate child {id}"),
            PartsError::InvalidChild(id) => write!(f, "child {id} has no active invoke"),
            PartsError::InvalidStateInput(s) => {
                write!(f, "state {} has an input but is inactive", s.0)
            }
        }
    }
}

impl core::error::Error for PartsError {}

impl<T: Types> Snapshot<T> {
    /// Reassemble a snapshot of the machine `def`, checking that the parts
    /// describe a state the kernel could have reached: a valid
    /// configuration, history values inside their parents, and timers that
    /// belong to active states.
    pub fn from_parts(def: &MachineDef, parts: SnapshotParts<T>) -> Result<Self, PartsError> {
        let n = def.state_count();
        let config = resized(&parts.config, n)?;
        check_config(def, &config, parts.status)?;

        let mut history = Vec::with_capacity(parts.history.len());
        for (h, v) in &parts.history {
            if h.index() >= n || !def.is_history(*h) {
                return Err(PartsError::InvalidHistory(*h));
            }
            let parent = def.parent(*h).expect("history states have a parent");
            let v = resized(v, n)?;
            if v.iter().any(|s| !def.is_descendant(s, parent)) {
                return Err(PartsError::InvalidHistory(*h));
            }
            history.push((*h, v));
        }
        history.sort_by_key(|e| e.0);
        if let Some(w) = history.windows(2).find(|w| w[0].0 == w[1].0) {
            return Err(PartsError::InvalidHistory(w[0].0));
        }

        for (i, t) in parts.timers.iter().enumerate() {
            match &t.key {
                TimerKey::Builtin(id) => {
                    let state = (0..n as u32)
                        .map(StateId)
                        .flat_map(|s| def.timers_of(s))
                        .find(|d| d.id == *id)
                        .map(|d| d.state)
                        .ok_or(PartsError::InvalidTimer(*id))?;
                    if !config.contains(state) || def.kind(state) == Kind::Final {
                        return Err(PartsError::InvalidTimer(*id));
                    }
                }
                TimerKey::Seq(s) if *s >= parts.next_seq => return Err(PartsError::InvalidSeq(*s)),
                _ => {}
            }
            if parts.timers[..i].iter().any(|o| o.key == t.key) {
                return Err(PartsError::DuplicateTimer(t.key.clone()));
            }
        }

        for (i, c) in parts.children.iter().enumerate() {
            if parts.children[..i].iter().any(|o| o.id == c.id) {
                return Err(PartsError::DuplicateChild(c.id.clone()));
            }
            if let Some(inv) = c.invoke {
                let ok = inv.index() < def.invoke_count()
                    && config.contains(def.invoke(inv).state)
                    && def.kind(def.invoke(inv).state) != Kind::Final;
                if !ok {
                    return Err(PartsError::InvalidChild(c.id.clone()));
                }
            }
        }

        let mut state_inputs = parts.state_inputs;
        state_inputs.sort_by_key(|e| e.0);
        if let Some(&(s, _)) = state_inputs.iter().find(|(s, _)| !config.contains(*s)) {
            return Err(PartsError::InvalidStateInput(s));
        }
        if let Some(w) = state_inputs.windows(2).find(|w| w[0].0 == w[1].0) {
            return Err(PartsError::InvalidStateInput(w[0].0));
        }

        Ok(Snapshot {
            status: parts.status,
            config,
            context: parts.context,
            history,
            timers: parts.timers,
            output: parts.output,
            error: parts.error,
            next_seq: parts.next_seq,
            children: parts.children,
            actor_ids: parts.actor_ids,
            state_inputs,
        })
    }

    /// Take the snapshot apart.
    pub fn into_parts(self) -> SnapshotParts<T> {
        SnapshotParts {
            status: self.status,
            config: self.config,
            context: self.context,
            history: self.history,
            timers: self.timers,
            output: self.output,
            error: self.error,
            next_seq: self.next_seq,
            children: self.children,
            actor_ids: self.actor_ids,
            state_inputs: self.state_inputs,
        }
    }

    /// The sequence number of the next delayed raise without an id (v6
    /// `nextTimerId`).
    pub fn next_seq(&self) -> u32 {
        self.next_seq
    }
}

/// `set` in a set sized for `n` states, as the kernel creates them.
fn resized(set: &StateSet, n: usize) -> Result<StateSet, PartsError> {
    let mut out = StateSet::with_capacity(n);
    for s in set.iter() {
        if s.index() >= n {
            return Err(PartsError::UnknownState(s));
        }
        out.insert(s);
    }
    Ok(out)
}

fn check_config(def: &MachineDef, config: &StateSet, status: Status) -> Result<(), PartsError> {
    if config.is_empty() {
        return if status == Status::Error {
            Ok(())
        } else {
            Err(PartsError::EmptyConfig)
        };
    }
    if !config.contains(StateId::ROOT) {
        return Err(PartsError::InvalidConfig(StateId::ROOT));
    }
    for s in config.iter() {
        let bad = match def.kind(s) {
            Kind::History(_) | Kind::Choice => true,
            Kind::Compound => {
                def.children(s)
                    .iter()
                    .filter(|&&c| config.contains(c))
                    .count()
                    != 1
            }
            Kind::Parallel => def.children(s).iter().any(|&c| !config.contains(c)),
            Kind::Atomic | Kind::Final => false,
        };
        let orphan = def.parent(s).is_some_and(|p| !config.contains(p));
        if bad || orphan {
            return Err(PartsError::InvalidConfig(s));
        }
    }
    Ok(())
}
