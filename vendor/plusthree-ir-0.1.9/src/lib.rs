//! Statechart IR: the builder, validation, flattening and interning that turn
//! a machine definition into an immutable, index-based [`MachineDef`].
//! See `docs/design.md` §4.
//!
//! # Overview
//!
//! - Describe a machine as a tree of [`StateConfig`] values (the untyped
//!   builder) and call [`MachineDef::build`]. Implementations are opaque
//!   [`FnId`]s and payloads are opaque [`DataId`]s; the caller keeps the
//!   tables they index.
//! - States are numbered in pre-order ([`StateId`] = v6 document order).
//!   The descendants of `s` are exactly `s+1 .. subtree_end(s)`.
//! - `after`, `timeout`/`onTimeout`, `onDone`, `onError` and invoke
//!   completions are rewritten into built-in [`TriggerKey`]s and
//!   [`TimerDef`]s; a `choice` state into one eventless function transition.
//! - [`MachineDef::candidates`] returns a state's transitions for an event in
//!   v6 `getCandidates` order.
//! - Static transitions carry a precomputed [`StaticPlan`]. Function and
//!   history transitions are resolved at runtime with [`MachineDef::resolve`]
//!   (v6 `getTransitionDomain`, `narrowParallelDomain`, `computeExitSet`) and
//!   [`MachineDef::enter_set`] (the entry-set part of v6 `enterStates`).
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

mod build;
mod config;
mod def;
mod error;
mod event;
mod plan;
mod stateset;

pub use config::{Delay, HistoryKind, InvokeConfig, Kind, StateConfig, TransitionConfig};
pub use def::{
    Body, DefaultEntry, InvokeDef, MachineDef, Semantics, StaticPlan, Targets, TimerDef, TimerKind,
    TransitionDef, Trigger,
};
pub use error::{BuildError, ErrorKind};
pub use plan::{NoHistory, Resolved, Resolver, Scratch};
pub use stateset::{Intersection as StateSetIntersection, Iter as StateSetIter, StateSet};

macro_rules! id_type {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub u32);

        impl $name {
            /// The id as a table index.
            #[inline]
            pub const fn index(self) -> usize {
                self.0 as usize
            }
        }
    };
}

id_type!(
    /// A state, numbered in pre-order (v6 document order). The root is `StateId(0)`.
    StateId
);
id_type!(
    /// A transition, an index into [`MachineDef::transition`]. The transitions
    /// of one state are contiguous and in definition order.
    TransitionId
);
id_type!(
    /// An interned event name. The built-in v6 events have fixed ids (the
    /// associated constants); user names follow.
    EventId
);
id_type!(
    /// An opaque implementation handle (transition function, entry/exit
    /// function, guard, delay, actor source, input mapper, ...). The IR never
    /// calls it; the layer above numbers and stores the implementations.
    FnId
);
id_type!(
    /// An opaque data handle, such as `meta`.
    DataId
);
id_type!(
    /// An interned tag.
    TagId
);
id_type!(
    /// A timer: one `after` entry, a state `timeout` or an invoke `timeout`.
    TimerId
);
id_type!(
    /// An invoke definition.
    InvokeId
);
id_type!(
    /// A wildcard event descriptor such as `"*"` or `"user.*"`.
    WildcardId
);

impl StateId {
    /// The root state.
    pub const ROOT: StateId = StateId(0);
}

impl EventId {
    /// `xstate.done.state`; the arg is the [`StateId`] that is done (v6
    /// `matches: { stateId }`).
    pub const DONE_STATE: EventId = EventId(0);
    /// `xstate.after`; the arg is the [`TimerId`].
    pub const AFTER: EventId = EventId(1);
    /// `xstate.timeout.state`; the arg is the [`TimerId`].
    pub const TIMEOUT_STATE: EventId = EventId(2);
    /// `xstate.done.actor`; the arg is the [`InvokeId`].
    pub const DONE_ACTOR: EventId = EventId(3);
    /// `xstate.error.actor`; the arg is the [`InvokeId`].
    pub const ERROR_ACTOR: EventId = EventId(4);
    /// `xstate.snapshot.actor`; the arg is the [`InvokeId`].
    pub const SNAPSHOT_ACTOR: EventId = EventId(5);
    /// `xstate.timeout.actor`; the arg is the [`InvokeId`].
    pub const TIMEOUT_ACTOR: EventId = EventId(6);
    /// `xstate.error.execution`; no arg.
    pub const ERROR_EXECUTION: EventId = EventId(7);
}

/// The names of the built-in events, indexed by their [`EventId`].
pub(crate) const BUILTIN_EVENTS: [&str; 8] = [
    "xstate.done.state",
    "xstate.after",
    "xstate.timeout.state",
    "xstate.done.actor",
    "xstate.error.actor",
    "xstate.snapshot.actor",
    "xstate.timeout.actor",
    "xstate.error.execution",
];

/// What an event transition is keyed by: an event and, for built-in events,
/// the payload v6 matches on (see the [`EventId`] constants).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TriggerKey {
    /// The event.
    pub event: EventId,
    /// The payload key, or [`TriggerKey::ANY`].
    pub arg: u32,
}

impl TriggerKey {
    /// The arg of user events, and of transitions that match any payload.
    pub const ANY: u32 = u32::MAX;

    /// A key for a user event.
    pub const fn event(event: EventId) -> Self {
        TriggerKey {
            event,
            arg: Self::ANY,
        }
    }

    /// A key for a built-in event with its payload key.
    pub const fn with_arg(event: EventId, arg: u32) -> Self {
        TriggerKey { event, arg }
    }
}
