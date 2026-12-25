//! Persisting and restoring a whole system (design §7): each actor persists
//! its own snapshot through [`Logic::persist`], with its children embedded
//! by the format; [`System::restore_from`](crate::System::restore_from)
//! rebuilds a system from a tree of [`RestoredActor`]s.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::time::Duration;

use plusthree_core::{ActorId, Status, Target, TimerKey};

use crate::logic::{Address, Cx, Delivery, Logic, LogicKind, Universe};
use crate::system::System;

/// Why a system or one of its actors could not be persisted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersistError {
    /// The actor.
    pub actor: Address,
    /// What went wrong.
    pub message: String,
}

impl fmt::Display for PersistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot persist {}: {}", self.actor, self.message)
    }
}

impl core::error::Error for PersistError {}

/// What an actor sees while it persists: its timers' deadlines and its
/// children, persisted.
pub struct PersistCx<'a, U: Universe> {
    pub(crate) system: &'a System<U>,
    pub(crate) address: &'a Address,
}

/// A child, as its parent persists it.
pub enum PersistedChild<U: Universe> {
    /// A child running in this system, with its own persisted snapshot.
    Local {
        /// Its address.
        address: Address,
        /// Its persisted snapshot.
        snapshot: U::Persisted,
    },
    /// A child that lives with another runtime: only its identity.
    Remote {
        /// Its address, as the other runtime knows it.
        address: Arc<str>,
        /// The other runtime's incarnation token, if it gave one.
        incarnation: Option<Arc<str>>,
    },
}

impl<U: Universe> PersistCx<'_, U> {
    /// The persisting actor's address.
    pub fn address(&self) -> &Address {
        self.address
    }

    /// The system's time.
    pub fn now(&self) -> Duration {
        self.system.now()
    }

    /// When the actor's timer `key` is due, in system time. A format writes
    /// it so that a restore keeps the deadline (D19).
    pub fn timer_due(&self, key: &TimerKey) -> Option<Duration> {
        self.system.timer_due(self.address, key)
    }

    /// The address of a target of the actor, if it exists now.
    pub fn resolve(&self, to: &Target) -> Option<Address> {
        self.system.resolve(self.address, to)
    }

    /// The actor's child `id`, persisted; `None` when the system has no
    /// such child.
    pub fn child(&self, id: &ActorId) -> Option<Result<PersistedChild<U>, PersistError>> {
        let address = self.address.child(id.as_str());
        let cell = self.system.cell(&address)?;
        if let Some((remote, incarnation)) = &cell.remote {
            return Some(Ok(PersistedChild::Remote {
                address: remote.clone(),
                incarnation: incarnation.clone(),
            }));
        }
        let cx = PersistCx {
            system: self.system,
            address: &address,
        };
        Some(
            cell.logic
                .persist(&cx)
                .map(|snapshot| PersistedChild::Local {
                    address: address.clone(),
                    snapshot,
                }),
        )
    }

    /// A [`PersistError`] for this actor.
    pub fn error(&self, message: impl Into<String>) -> PersistError {
        PersistError {
            actor: self.address.clone(),
            message: message.into(),
        }
    }
}

/// An actor of a system being restored, with its children.
pub struct RestoredActor<U: Universe> {
    /// Its logic, ready to resume: a machine that keeps its state
    /// ([`MachineActor::restored`](crate::MachineActor::restored)), or
    /// logic that starts over.
    pub logic: Box<dyn Logic<U>>,
    /// Its pending timers with their remaining delays.
    pub timers: Vec<(TimerKey, Duration)>,
    /// Its children, in creation order.
    pub children: Vec<RestoredChild<U>>,
}

/// A child of a [`RestoredActor`].
pub struct RestoredChild<U: Universe> {
    /// Its id within the parent.
    pub id: ActorId,
    /// Its source name.
    pub src: Option<Arc<str>>,
    /// Its system registry key.
    pub registry_key: Option<Arc<str>>,
    /// Whether it delivers its snapshots to the parent.
    pub sync_snapshot: bool,
    /// The child.
    pub actor: RestoredChildActor<U>,
}

/// A restored child: running here, or living with another runtime.
pub enum RestoredChildActor<U: Universe> {
    /// A child running in this system.
    Local(RestoredActor<U>),
    /// A child that lives with another runtime (v6 remote handle). Events
    /// sent to it go to the host as [`Notice::Remote`](crate::Notice::Remote).
    Remote {
        /// Its address, kept verbatim.
        address: Arc<str>,
        /// The other runtime's incarnation token.
        incarnation: Option<Arc<str>>,
        /// The lifecycle-only snapshot it shows (v6: `{status: "active"}`).
        snapshot: U::Snapshot,
    },
}

/// The local stand-in for a remote child: always active, with a fixed
/// snapshot. The system routes its events to the host.
pub(crate) struct RemoteActor<U: Universe> {
    pub(crate) snapshot: U::Snapshot,
    pub(crate) status: Status,
}

impl<U: Universe> Logic<U> for RemoteActor<U> {
    fn kind(&self) -> LogicKind {
        LogicKind::Remote
    }

    fn init(&mut self, _: &mut Cx<'_, U>) {}

    fn receive(&mut self, delivery: Delivery<U>, _: &mut Cx<'_, U>) {
        if let Delivery::Stop = delivery {
            self.status = Status::Stopped;
        }
    }

    fn discard(&mut self) {
        self.status = Status::Stopped;
    }

    fn status(&self) -> Status {
        self.status
    }

    fn snapshot(&self) -> U::Snapshot {
        self.snapshot.clone()
    }

    fn output(&self) -> Option<U::Output> {
        None
    }

    fn error(&self) -> Option<U::Error> {
        None
    }

    fn persist(&self, cx: &PersistCx<'_, U>) -> Result<U::Persisted, PersistError> {
        Err(cx.error("a remote actor is persisted by the runtime that owns it"))
    }
}
