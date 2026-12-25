//! The plusthree statechart kernel: snapshots, `step`, selection,
//! microsteps and effects. Use it through the `plusthree` crate, which
//! re-exports all of it at its root; that crate's docs explain the
//! concepts and have the examples.
//!
//! - [`Types`], [`Context`] and [`Event`] are the user's type contract.
//! - [`Machine`] binds a [`MachineDef`](plusthree_ir::MachineDef) to its
//!   [`Implementation`]s.
//! - [`Machine::initial`], [`Machine::step`] and [`Machine::fire`] run
//!   macrosteps in place on a [`Snapshot`], writing [`Effect`]s into a
//!   reusable [`Effects`] buffer. [`Observer`] sees every microstep.
//! - [`host::Driven`] runs a machine for a host on its own clock, calling
//!   the host back to start and stop timers; [`host::Timers`], which it
//!   uses, keeps a host's timer handles in step with the timer effects.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

mod actor;
mod args;
mod builder;
mod children;
mod effects;
pub mod host;
mod inspect;
mod kernel;
mod machine;
mod parts;
mod show;
mod snapshot;
mod types;

pub use actor::{ActorEnv, ActorId, Child, Children, SpawnOptions, Target};
pub use args::{Args, Enq, Patch, TargetList, Transition};
pub use builder::{
    ActionOutput, ActorEvent, AfterDelay, DelayOutput, GuardOutput, InvokeBuilder, KindOf,
    StateBuilder, StateKey, StateRef, TransitionBuilder, TransitionOutput,
};
pub use effects::{Effect, Effects, Microstep, MicrostepKind, Observer, Taken};
pub use inspect::{MicrostepRecord, Microsteps};
pub use kernel::Outcome;
pub use machine::{
    ActionFn, ActorFn, BindError, ContextFn, DelayFn, GuardFn, Implementation, InputFn, Label,
    Machine, OutputFn, Role, TransitionFn,
};
pub use parts::{PartsError, SnapshotParts};
pub use show::{FieldValue, ShowField, VariantName};
pub use snapshot::{Snapshot, StateValue, Status};
pub use types::{
    AnyData, ChildOutput, ChildSnapshot, Context, DoneData, Envelope, Event, EventKinds, ExecError,
    LogRecord, LogicalTimer, Message, StateInput, TimerEvent, TimerKey, TimerName, Types,
};
