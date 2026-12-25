//! Children: the actors a machine invokes or spawns (design §8, §13.3).

use alloc::sync::Arc;
use core::fmt;

/// The actor kinds a machine can invoke or spawn, usually a
/// `#[derive(Children)]` enum whose variants carry each child's input. A
/// value is a child *source*: the kernel stores it with the child and hands it
/// to the host in [`Effect::Spawn`](crate::Effect::Spawn), and the host starts
/// the matching actor logic.
///
/// `()` is the source type of a machine without children.
pub trait Children: Clone + 'static {
    /// The output of a child that completed (`xstate.done.actor`).
    type Output;
    /// A child's snapshot, as seen by `onSnapshot` (`xstate.snapshot.actor`).
    type Snapshot;
    /// Events this machine sends to other actors with
    /// [`Enq::send_to`](crate::Enq::send_to): its children, its parent, the
    /// actors in the system registry, or itself.
    type Message: Clone;

    /// The source name: the registry name of the actor logic. Spawned
    /// children without an id get `"{src}:{n}"`.
    fn src(&self) -> &str;
}

impl Children for () {
    type Output = ();
    type Snapshot = ();
    type Message = ();

    fn src(&self) -> &str {
        ""
    }
}

/// The id of a child within its parent (v6 `actorId`). Cheap to clone.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ActorId(Arc<str>);

impl ActorId {
    /// The id.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for ActorId {
    fn from(s: &str) -> Self {
        ActorId(s.into())
    }
}

impl From<alloc::string::String> for ActorId {
    fn from(s: alloc::string::String) -> Self {
        ActorId(s.into())
    }
}

impl From<Arc<str>> for ActorId {
    fn from(s: Arc<str>) -> Self {
        ActorId(s)
    }
}

impl fmt::Debug for ActorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

impl fmt::Display for ActorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where [`Enq::send_to`](crate::Enq::send_to) sends an event.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    /// A child of this machine, by id.
    Child(ActorId),
    /// The actor that spawned or invoked this machine (v6 `sendParent`).
    Parent,
    /// This machine itself, through its mailbox: an external event, unlike
    /// [`Enq::raise`](crate::Enq::raise).
    Myself,
    /// The actor registered in the system under this key (v6
    /// `system.get(key)`).
    System(Arc<str>),
}

/// What the kernel needs to know about the system a machine runs in. It is
/// read while the macrostep runs, to resolve [`Target`]s: a target that does
/// not exist becomes an [`Effect::DeadLetter`](crate::Effect::DeadLetter),
/// as in v6.
///
/// `()` is a root machine in an empty system.
pub trait ActorEnv {
    /// Whether this machine has a parent.
    fn has_parent(&self) -> bool {
        false
    }

    /// Whether an actor is registered under `key`.
    fn is_registered(&self, key: &str) -> bool {
        let _ = key;
        false
    }
}

impl ActorEnv for () {}

/// A child of a machine, as stored in its [`Snapshot`](crate::Snapshot).
/// The child's own state lives with the host (design §8).
pub struct Child<T: crate::Types> {
    /// Its id within the parent.
    pub id: ActorId,
    /// Its source (logic and input).
    pub src: T::Children,
    /// The invoke that started it; `None` for a spawned child.
    pub invoke: Option<plusthree_ir::InvokeId>,
    /// Its system registry key (v6 `registryKey`).
    pub registry_key: Option<Arc<str>>,
    /// Whether the parent receives its snapshots (`xstate.snapshot.actor`).
    pub sync_snapshot: bool,
}

impl<T: crate::Types> Clone for Child<T> {
    fn clone(&self) -> Self {
        Child {
            id: self.id.clone(),
            src: self.src.clone(),
            invoke: self.invoke,
            registry_key: self.registry_key.clone(),
            sync_snapshot: self.sync_snapshot,
        }
    }
}

impl<T: crate::Types> fmt::Debug for Child<T>
where
    T::Children: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Child")
            .field("id", &self.id)
            .field("src", &self.src)
            .field("invoke", &self.invoke)
            .field("registry_key", &self.registry_key)
            .field("sync_snapshot", &self.sync_snapshot)
            .finish()
    }
}

/// Options of [`Enq::spawn`](crate::Enq::spawn), built with setters:
/// `SpawnOptions::new().id("worker").sync_snapshot(true)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SpawnOptions {
    /// The child's id. Without one the child gets `"{src}:{n}"`, numbered
    /// per source from 0 in this machine.
    pub id: Option<ActorId>,
    /// Register the child in the system under this key.
    pub registry_key: Option<Arc<str>>,
    /// Deliver the child's snapshots to this machine.
    pub sync_snapshot: bool,
}

impl SpawnOptions {
    /// No id, no registry key, no snapshots.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the child's id.
    pub fn id(mut self, id: impl Into<ActorId>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// Register the child in the system under `key`.
    pub fn registry_key(mut self, key: impl Into<Arc<str>>) -> Self {
        self.registry_key = Some(key.into());
        self
    }

    /// Whether to deliver the child's snapshots to this machine.
    pub fn sync_snapshot(mut self, sync: bool) -> Self {
        self.sync_snapshot = sync;
        self
    }
}
