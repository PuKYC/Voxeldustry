//! What an actor is to the system: [`Logic`], the [`Cx`] it runs with, and
//! the [`Command`]s it hands back.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::time::Duration;

use plusthree_core::{ActorEnv, ActorId, Status, Target, TimerKey};
use plusthree_ir::{StateId, TransitionId};

use crate::persist::{PersistCx, PersistError};

/// The value types that flow through a system. Every actor in a system
/// speaks them; a machine actor converts between them and its own
/// [`Types`](plusthree_core::Types) with a [`Bridge`](crate::Bridge).
pub trait Universe: 'static {
    /// Events sent between actors.
    type Event: Clone + Send;
    /// Actor outputs (`xstate.done.actor`).
    type Output: Clone + Send;
    /// Actor errors (`xstate.error.actor`).
    type Error: Clone + Send;
    /// Published actor snapshots (`xstate.snapshot.actor`, inspection).
    type Snapshot: Clone + Send;
    /// Actions the host executes.
    type Effect: Clone + Send;
    /// Emitted events.
    type Emitted: Clone + Send;
    /// An actor's persisted snapshot (design §7), such as v6's persisted
    /// JSON. A machine's embeds its children's.
    type Persisted: Send;
}

/// The address of an actor: the root's id, then each child id down the
/// tree, joined by `/` (`parent/worker/leaf`).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Address(Arc<str>);

impl Address {
    /// The address of a root actor.
    pub fn root(id: &str) -> Self {
        Address(id.into())
    }

    /// The address of this actor's child `id`.
    pub fn child(&self, id: &str) -> Self {
        let mut s = alloc::string::String::with_capacity(self.0.len() + 1 + id.len());
        s.push_str(&self.0);
        s.push('/');
        s.push_str(id);
        Address(s.into())
    }

    /// The parent's address; `None` for a root address.
    pub fn parent(&self) -> Option<Address> {
        self.0.rsplit_once('/').map(|(p, _)| Address(p.into()))
    }

    /// The address.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// How an async actor settled.
pub enum Settlement<U: Universe> {
    /// Resolved, with an output or without one.
    Resolve(Option<U::Output>),
    /// Rejected.
    Reject(U::Error),
}

impl<U: Universe> Clone for Settlement<U> {
    fn clone(&self) -> Self {
        match self {
            Settlement::Resolve(o) => Settlement::Resolve(o.clone()),
            Settlement::Reject(e) => Settlement::Reject(e.clone()),
        }
    }
}

/// What an actor processes in one macrostep.
#[non_exhaustive]
pub enum Delivery<U: Universe> {
    /// The actor's initial transition (`xstate.init`). Only seen in
    /// inspection: [`Logic::init`] computes it.
    Init,
    /// An event from another actor or from outside.
    Event(U::Event),
    /// A child completed.
    Done {
        /// The child.
        id: ActorId,
        /// Its output.
        output: Option<U::Output>,
    },
    /// A child failed.
    Error {
        /// The child.
        id: ActorId,
        /// Its error.
        error: U::Error,
    },
    /// A child published a snapshot.
    Snapshot {
        /// The child.
        id: ActorId,
        /// The snapshot.
        snapshot: U::Snapshot,
    },
    /// One of the actor's timers is due (v6 `xstate.timer`).
    Timer(TimerKey),
    /// An async actor settled (`xstate.async.resolve` / `reject`).
    Settle(Settlement<U>),
    /// A callback actor passes an event to its parent
    /// (`xstate.callback.sendBack`).
    SendBack(U::Event),
    /// The actor is stopped (`xstate.stop`).
    Stop,
}

impl<U: Universe> Clone for Delivery<U> {
    fn clone(&self) -> Self {
        match self {
            Delivery::Init => Delivery::Init,
            Delivery::Event(e) => Delivery::Event(e.clone()),
            Delivery::Done { id, output } => Delivery::Done {
                id: id.clone(),
                output: output.clone(),
            },
            Delivery::Error { id, error } => Delivery::Error {
                id: id.clone(),
                error: error.clone(),
            },
            Delivery::Snapshot { id, snapshot } => Delivery::Snapshot {
                id: id.clone(),
                snapshot: snapshot.clone(),
            },
            Delivery::Timer(k) => Delivery::Timer(k.clone()),
            Delivery::Settle(s) => Delivery::Settle(s.clone()),
            Delivery::SendBack(e) => Delivery::SendBack(e.clone()),
            Delivery::Stop => Delivery::Stop,
        }
    }
}

/// The kind of actor logic, as inspection and traces name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LogicKind {
    /// A state machine.
    Machine,
    /// Async logic (a future producing an output or an error).
    Async,
    /// Callback logic.
    Callback,
    /// A child that lives with another runtime.
    Remote,
    /// Anything else.
    Other,
}

/// A transition a machine took, for inspection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransitionRecord {
    /// The state that declares it.
    pub source: StateId,
    /// The transition.
    pub transition: TransitionId,
    /// Its resolved targets.
    pub targets: Vec<StateId>,
    /// Its `reenter` flag.
    pub reenter: bool,
}

/// An executed action, for inspection.
pub enum Action<U: Universe> {
    /// A user action.
    Custom(U::Effect),
    /// An emitted event.
    Emit(U::Emitted),
    /// A built-in action, by its v6 type (`"@xstate.sendTo"`, ...).
    Builtin(&'static str),
}

impl<U: Universe> Clone for Action<U> {
    fn clone(&self) -> Self {
        match self {
            Action::Custom(e) => Action::Custom(e.clone()),
            Action::Emit(e) => Action::Emit(e.clone()),
            Action::Builtin(t) => Action::Builtin(t),
        }
    }
}

/// Something an actor sent or scheduled in a macrostep, for inspection.
pub struct Sent<T, U: Universe> {
    /// The target: a [`Target`] in a [`Report`], its address (if it exists)
    /// in an [`Inspection`](crate::Inspection).
    pub to: T,
    /// What was sent: an event, or a notification to the parent.
    pub delivery: Delivery<U>,
    /// For a delayed send or raise: its delay and timer key.
    pub delay: Option<(Duration, TimerKey)>,
}

impl<T: Clone, U: Universe> Clone for Sent<T, U> {
    fn clone(&self) -> Self {
        Sent {
            to: self.to.clone(),
            delivery: self.delivery.clone(),
            delay: self.delay.clone(),
        }
    }
}

impl<U: Universe> Sent<Target, U> {
    /// An event sent at once.
    pub fn now(to: Target, event: U::Event) -> Self {
        Sent {
            to,
            delivery: Delivery::Event(event),
            delay: None,
        }
    }
}

/// What an actor reports about one macrostep (v6 `@xstate.transition`).
pub struct Report<U: Universe> {
    /// Whether the macrostep is published at all.
    pub publish: bool,
    /// The actor was restored from a persisted state and started without a
    /// transition.
    pub restored: bool,
    /// The transitions taken, in order, across all microsteps.
    pub transitions: Vec<TransitionRecord>,
    /// The executed actions, in order.
    pub actions: Vec<Action<U>>,
    /// The events sent to other actors or scheduled, in order.
    pub sent: Vec<Sent<Target, U>>,
}

impl<U: Universe> Default for Report<U> {
    fn default() -> Self {
        Report {
            publish: false,
            restored: false,
            transitions: Vec::new(),
            actions: Vec::new(),
            sent: Vec::new(),
        }
    }
}

/// A child to create.
pub struct Spawn<U: Universe> {
    /// Its id within the parent.
    pub id: ActorId,
    /// Its source name.
    pub src: Arc<str>,
    /// Its logic, not initialized yet.
    pub logic: Box<dyn Logic<U>>,
    /// Register it under this key.
    pub registry_key: Option<Arc<str>>,
    /// Deliver its snapshots to the parent.
    pub sync_snapshot: bool,
}

/// Outside work of an actor, for the host to run: a future that settles the
/// actor (an async actor's promise). See [`Notice::Task`](crate::Notice::Task).
pub type Task<U> = core::pin::Pin<Box<dyn core::future::Future<Output = Settlement<U>> + Send>>;

/// Makes an actor's [`Task`] when the actor starts (again, when restored).
pub type TaskFn<U> = Arc<dyn Fn() -> Task<U> + Send + Sync>;

/// Something an actor asks the system to do after its macrostep.
#[non_exhaustive]
pub enum Command<U: Universe> {
    /// Deliver an event to another actor.
    Send {
        /// The target.
        to: Target,
        /// The event.
        event: U::Event,
    },
    /// Deliver something to this actor itself, through the queue.
    Myself(Delivery<U>),
    /// Report a send to a target that does not exist (`missingTarget`).
    DeadLetter {
        /// The missing target.
        to: Target,
        /// The event.
        event: U::Event,
    },
    /// Create a child.
    Spawn(Spawn<U>),
    /// Start a child created earlier.
    Start(ActorId),
    /// Stop a child.
    Stop(ActorId),
    /// Schedule one of this actor's timers. Scheduling a pending key
    /// replaces it.
    Schedule {
        /// The timer key.
        key: TimerKey,
        /// The delay from now.
        delay: Duration,
    },
    /// Cancel one of this actor's timers.
    Cancel(TimerKey),
    /// A user action for the host.
    Effect(U::Effect),
    /// An emitted event for the host.
    Emit(U::Emitted),
    /// Outside work for the host to run; its result settles this actor.
    Task(Task<U>),
}

/// An actor's behavior. The system owns one boxed `Logic` per actor and calls
/// it for each macrostep, one at a time (run to completion).
pub trait Logic<U: Universe>: Send {
    /// The kind of logic.
    fn kind(&self) -> LogicKind;

    /// Compute the initial state, when the actor is created. The commands
    /// and the report are held until the actor starts.
    fn init(&mut self, cx: &mut Cx<'_, U>);

    /// The actor starts: begin outside work (an async actor's settlement, a
    /// callback's start events). Called after the commands of [`init`]
    /// ran. Nothing by default.
    ///
    /// [`init`]: Logic::init
    fn start(&mut self, cx: &mut Cx<'_, U>) {
        let _ = cx;
    }

    /// Process one delivery.
    fn receive(&mut self, delivery: Delivery<U>, cx: &mut Cx<'_, U>);

    /// The actor was stopped before it started: it never ran, publishes
    /// nothing, and is stopped now.
    fn discard(&mut self);

    /// The status.
    fn status(&self) -> Status;

    /// The current snapshot, as published.
    fn snapshot(&self) -> U::Snapshot;

    /// The output, once done.
    fn output(&self) -> Option<U::Output>;

    /// The error, once failed.
    fn error(&self) -> Option<U::Error>;

    /// Whether the logical timer `key` is pending, so its delivery is a
    /// macrostep. Logic without logical timers says yes.
    fn has_timer(&self, key: &TimerKey) -> bool {
        let _ = key;
        true
    }

    /// The actor's persisted snapshot (design §7), its children embedded
    /// through [`PersistCx::child`]. Logic that cannot be persisted fails,
    /// which is the default.
    fn persist(&self, cx: &PersistCx<'_, U>) -> Result<U::Persisted, PersistError> {
        Err(cx.error("this logic cannot be persisted"))
    }
}

/// The context of one macrostep: where the actor is, and where its
/// commands and report go.
pub struct Cx<'a, U: Universe> {
    pub(crate) address: &'a Address,
    pub(crate) now: Duration,
    pub(crate) has_parent: bool,
    pub(crate) registry: &'a [(Arc<str>, Address)],
    pub(crate) timers: &'a [crate::SystemTimer],
    pub(crate) incarnation: u64,
    pub(crate) commands: Vec<Command<U>>,
    pub(crate) report: Report<U>,
}

impl<'a, U: Universe> Cx<'a, U> {
    pub(crate) fn new(
        address: &'a Address,
        now: Duration,
        has_parent: bool,
        registry: &'a [(Arc<str>, Address)],
        timers: &'a [crate::SystemTimer],
        incarnation: u64,
    ) -> Self {
        Cx {
            address,
            now,
            has_parent,
            registry,
            timers,
            incarnation,
            commands: Vec::new(),
            report: Report::default(),
        }
    }

    /// This actor's address.
    pub fn address(&self) -> &Address {
        self.address
    }

    /// The system's time.
    pub fn now(&self) -> Duration {
        self.now
    }

    /// The address of a target of this actor: a child (whether or not it
    /// exists), the parent, itself, or the actor registered under a key.
    pub fn resolve(&self, to: &Target) -> Option<Address> {
        match to {
            Target::Child(id) => Some(self.address.child(id.as_str())),
            Target::Parent if self.has_parent => self.address.parent(),
            Target::Parent => None,
            Target::Myself => Some(self.address.clone()),
            Target::System(key) => self
                .registry
                .iter()
                .find(|(k, _)| k == key)
                .map(|e| e.1.clone()),
        }
    }

    /// When this actor's timer `key` is due, as scheduled before this
    /// macrostep.
    pub fn timer_due(&self, key: &TimerKey) -> Option<Duration> {
        self.timers
            .iter()
            .find(|t| {
                &t.actor == self.address && t.incarnation == self.incarnation && &t.key == key
            })
            .map(|t| t.due)
    }

    /// Queue a command.
    pub fn push(&mut self, command: Command<U>) {
        self.commands.push(command);
    }

    /// The report of this macrostep.
    pub fn report(&mut self) -> &mut Report<U> {
        &mut self.report
    }
}

impl<U: Universe> ActorEnv for Cx<'_, U> {
    fn has_parent(&self) -> bool {
        self.has_parent
    }

    fn is_registered(&self, key: &str) -> bool {
        self.registry.iter().any(|(k, _)| &**k == key)
    }
}

/// `Debug` for a type generic over a [`Universe`], bounded on the
/// universe's value types rather than on the universe itself.
macro_rules! universe_debug {
    ($(impl$([$($gen:tt)*])? for $ty:ty => |$s:ident, $f:ident| $body:expr;)*) => {$(
        impl<$($($gen)*,)? U: crate::Universe> ::core::fmt::Debug for $ty
        where
            U::Event: ::core::fmt::Debug,
            U::Output: ::core::fmt::Debug,
            U::Error: ::core::fmt::Debug,
            U::Snapshot: ::core::fmt::Debug,
            U::Effect: ::core::fmt::Debug,
            U::Emitted: ::core::fmt::Debug,
        {
            fn fmt(&self, $f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                let $s = self;
                $body
            }
        }
    )*};
}
pub(crate) use universe_debug;

universe_debug! {
    impl for Settlement<U> => |s, f| match s {
        Settlement::Resolve(o) => f.debug_tuple("Resolve").field(o).finish(),
        Settlement::Reject(e) => f.debug_tuple("Reject").field(e).finish(),
    };
    impl for Delivery<U> => |s, f| match s {
        Delivery::Init => f.write_str("Init"),
        Delivery::Event(e) => f.debug_tuple("Event").field(e).finish(),
        Delivery::Done { id, output } => {
            f.debug_struct("Done").field("id", id).field("output", output).finish()
        }
        Delivery::Error { id, error } => {
            f.debug_struct("Error").field("id", id).field("error", error).finish()
        }
        Delivery::Snapshot { id, snapshot } => f
            .debug_struct("Snapshot")
            .field("id", id)
            .field("snapshot", snapshot)
            .finish(),
        Delivery::Timer(k) => f.debug_tuple("Timer").field(k).finish(),
        Delivery::Settle(r) => f.debug_tuple("Settle").field(r).finish(),
        Delivery::SendBack(e) => f.debug_tuple("SendBack").field(e).finish(),
        Delivery::Stop => f.write_str("Stop"),
    };
    impl for Action<U> => |s, f| match s {
        Action::Custom(e) => f.debug_tuple("Custom").field(e).finish(),
        Action::Emit(e) => f.debug_tuple("Emit").field(e).finish(),
        Action::Builtin(t) => f.debug_tuple("Builtin").field(t).finish(),
    };
    impl[T: fmt::Debug] for Sent<T, U> => |s, f| f
        .debug_struct("Sent")
        .field("to", &s.to)
        .field("delivery", &s.delivery)
        .field("delay", &s.delay)
        .finish();
}
