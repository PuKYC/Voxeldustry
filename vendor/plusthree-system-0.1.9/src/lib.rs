//! A pure, deterministic actor system for plusthree: a port of XState v6's
//! `systemTransition` / `advanceSystemTime`.
//!
//! A [`System`] holds every actor of one tree, the registry, one FIFO
//! message queue, and the timers in system time. Each actor is a boxed
//! [`Logic`]: a kernel machine ([`MachineActor`]), async logic
//! ([`AsyncActor`]) or callback logic ([`CallbackActor`]). An actor runs one
//! macrostep at a time to completion; its commands are then carried out,
//! and messages it sent are queued behind those already queued
//! (DEVIATIONS.md D18). The
//! system never sleeps or does I/O: the host advances time and settles async
//! work, and drains [`Notice`]s (effects, emitted events, dead letters and
//! v6 inspection events).
//!
//! Use it through the `plusthree` crate, as `plusthree::system`. A typed
//! machine joins a system through a [`Bridge`] that converts its values to
//! the system's [`Universe`]; the `actor_system` example of the `plusthree`
//! crate runs one actor per mail account that way.
//!
//! Here the host does the outside work of an async job itself and settles
//! it:
//!
//! ```
//! use core::time::Duration;
//! use plusthree_core::Status;
//! use plusthree_system::{Address, AsyncActor, AsyncPlan, Notice, Settlement, System, Universe};
//!
//! struct U;
//! impl Universe for U {
//!     type Event = &'static str;
//!     type Output = u32;
//!     type Error = &'static str;
//!     type Snapshot = Status;
//!     type Effect = ();
//!     type Emitted = ();
//!     type Persisted = ();
//! }
//!
//! // No task: the host settles the job with `System::settle`.
//! let plan = AsyncPlan { on_start: None, timeout: None, task: None };
//! let job = Box::new(AsyncActor::new(plan, |s| s.status));
//! let mut sys = System::<U>::new("job", job, Duration::ZERO).unwrap();
//! let root = Address::root("job");
//! assert_eq!(sys.status(&root), Some(Status::Active));
//!
//! sys.settle(&root, Settlement::Resolve(Some(7))).unwrap();
//! assert_eq!(sys.status(&root), Some(Status::Done));
//! assert_eq!(sys.actor(&root).unwrap().output(), Some(7));
//! // Every macrostep is reported as an inspection notice.
//! assert!(sys.drain().any(|n| matches!(n, Notice::Inspection(_))));
//! ```
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

mod basic;
mod logic;
mod machine;
mod persist;
mod system;

pub use basic::{
    ASYNC_TIMEOUT, AsyncActor, AsyncPersist, AsyncPlan, AsyncSnapshot, Callback, CallbackActor,
    CallbackPersist,
};
pub use logic::{
    Action, Address, Command, Cx, Delivery, Logic, LogicKind, Report, Sent, Settlement, Spawn,
    Task, TaskFn, TransitionRecord, Universe,
};
pub use machine::{Bridge, MachineActor, MachineSource, MacrostepInfo, Probe};
pub use persist::{
    PersistCx, PersistError, PersistedChild, RestoredActor, RestoredChild, RestoredChildActor,
};
pub use system::{
    DeadLetter, DeadLetterReason, Inspection, Notice, System, SystemError, SystemTimer, TaskId,
};
