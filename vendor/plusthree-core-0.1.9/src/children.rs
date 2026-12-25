//! Children in the kernel (design §8): spawning and stopping invokes,
//! `enq.spawn`/`enq.stop`/`enq.send_to`, actor events, and stopping a
//! machine. The hooks are called from the microstep in `kernel.rs`.

use alloc::format;
use alloc::sync::Arc;
use alloc::vec::Vec;

use plusthree_ir::{EventId, InvokeId, StateId, TriggerKey};

use crate::actor::{ActorEnv, ActorId, Child, Children, SpawnOptions};
use crate::args::Op;
use crate::effects::{ChildUndo, Effect, Effects, MicrostepKind, Observer, TimerUndo};
use crate::kernel::{First, Outcome, Run, Selector, begin};
use crate::machine::Machine;
use crate::snapshot::{Snapshot, Status};
use crate::types::{Envelope, ExecError, LogicalTimer, TimerEvent, TimerKey, Types};

type Res<T, R> = Result<R, ExecError<<T as Types>::Error>>;

impl<T: Types> Machine<T> {
    /// [`step`](Self::step) for a machine running in an actor system
    /// described by `env` (`&()` outside a system), with an [`Observer`]
    /// (`&mut ()` for none). It takes any event from outside the machine:
    /// a user event
    /// ([`Envelope::Event`]) or an event about a child
    /// ([`Envelope::DoneActor`], [`Envelope::ErrorActor`],
    /// [`Envelope::SnapshotActor`]). Internal events (`xstate.after`,
    /// `xstate.done.state`, ...) cannot be injected and are unhandled.
    ///
    /// A child's done or error event removes it from the children whether or
    /// not a transition handles it. An unhandled error event fails the
    /// machine with the child's error ([`Status::Error`]).
    pub fn step_with(
        &self,
        snap: &mut Snapshot<T>,
        event: Envelope<T>,
        fx: &mut Effects<T>,
        env: &dyn ActorEnv,
        obs: &mut impl Observer<T>,
    ) -> Outcome {
        match event {
            Envelope::Event(_)
            | Envelope::DoneActor { .. }
            | Envelope::ErrorActor { .. }
            | Envelope::SnapshotActor { .. } => {
                self.macrostep(snap, First::Event(event), fx, env, obs)
            }
            _ => {
                fx.list.clear();
                Outcome::Unhandled
            }
        }
    }

    /// Stop the machine (v6 `xstate.stop`), as its parent or host does: stop
    /// every child, cancel every timer, and take [`Status::Stopped`]. No exit
    /// functions run. The observer sees one [`MicrostepKind::Stop`]
    /// microstep. A machine that is not active is unhandled.
    pub fn stop(&self, snap: &mut Snapshot<T>, fx: &mut Effects<T>) -> Outcome {
        self.stop_with(snap, fx, &mut ())
    }

    /// [`stop`](Self::stop) with an [`Observer`].
    pub fn stop_with(
        &self,
        snap: &mut Snapshot<T>,
        fx: &mut Effects<T>,
        obs: &mut impl Observer<T>,
    ) -> Outcome {
        fx.list.clear();
        if snap.status != Status::Active {
            return Outcome::Unhandled;
        }
        begin(snap, &mut fx.scratch);
        let mut run = Run {
            m: self,
            snap,
            s: &mut fx.scratch,
            fx: &mut fx.list,
            obs,
            env: &(),
            changed: false,
        };
        run.s.taken.clear();
        run.shut_down(Status::Stopped);
        run.observe(MicrostepKind::Stop, None, 0, false);
        Outcome::Handled
    }
}

impl<T: Types> Selector<'_, T> {
    /// The trigger key of an actor event: keyed by the invoke that started
    /// the child, or by no invoke for a spawned child.
    pub(crate) fn actor_key(&self, ev: &Envelope<T>) -> Option<TriggerKey> {
        let event = match ev {
            Envelope::DoneActor { .. } => EventId::DONE_ACTOR,
            Envelope::ErrorActor { .. } => EventId::ERROR_ACTOR,
            Envelope::SnapshotActor { .. } => EventId::SNAPSHOT_ACTOR,
            Envelope::TimeoutActor(t) => return Some(self.m.def.timer(*t).event),
            _ => return None,
        };
        let id = ev.actor_id()?;
        let arg = self
            .snap
            .children
            .iter()
            .find(|c| &c.id == id)
            .and_then(|c| c.invoke)
            .map_or(TriggerKey::ANY, |i| i.0);
        Some(TriggerKey::with_arg(event, arg))
    }
}

impl<T: Types, O: Observer<T>> Run<'_, T, O> {
    /// Resolve `enq.send_to`, `enq.spawn` and `enq.stop`.
    pub(crate) fn resolve_actor_op(&mut self, op: Op<T>) -> Res<T, ()> {
        match op {
            Op::SendTo {
                to,
                event,
                delay,
                found,
            } => {
                if !found {
                    self.fx.push(Effect::DeadLetter { to, event });
                } else if let Some((delay, id)) = delay {
                    let key = match id {
                        Some(id) => TimerKey::Id(id),
                        None => {
                            let seq = self.snap.next_seq;
                            self.snap.next_seq += 1;
                            TimerKey::Seq(seq)
                        }
                    };
                    self.schedule(LogicalTimer {
                        key,
                        delay,
                        event: TimerEvent::Send { to, event },
                    });
                } else {
                    self.fx.push(Effect::SendTo { to, event });
                }
            }
            Op::Spawn(src, options) => self.spawn(src, options, None)?,
            Op::Stop(id) => {
                self.stop_child(&id);
            }
            _ => unreachable!("resolved by resolve_ops"),
        }
        Ok(())
    }

    /// Spawn the invokes of entered state `st` (before its entry function).
    pub(crate) fn spawn_invokes(&mut self, st: StateId, ev: &Envelope<T>) -> Res<T, ()> {
        let def = &self.m.def;
        for k in 0..def.invokes_of(st).len() {
            let inv = &def.invokes_of(st)[k];
            let src = (self.m.actor_fn(inv.src))(&Self::args(self.m, self.snap, ev, st))
                .map_err(ExecError::User)?;
            let options = SpawnOptions {
                id: Some(ActorId::from(&*inv.actor_id)),
                registry_key: inv.registry_key.as_deref().map(Arc::from),
                sync_snapshot: inv.sync_snapshot,
            };
            self.spawn(src, options, Some(inv.id))?;
        }
        Ok(())
    }

    /// Stop the children of the invokes of exited state `st` (after its exit
    /// function).
    pub(crate) fn stop_invokes(&mut self, st: StateId) {
        let def = &self.m.def;
        for k in 0..def.invokes_of(st).len() {
            let id = &def.invokes_of(st)[k].actor_id;
            if let Some(c) = self.snap.children.iter().find(|c| c.id.as_str() == &**id) {
                let id = c.id.clone();
                self.stop_child(&id);
            }
        }
    }

    fn spawn(
        &mut self,
        src: T::Children,
        options: SpawnOptions,
        invoke: Option<InvokeId>,
    ) -> Res<T, ()> {
        let id = child_id(
            &mut self.snap.actor_ids,
            &mut self.s.journal.actor_ids,
            options.id,
            invoke.is_some(),
            src.src(),
        );
        if self.snap.has_child(&id) {
            return Err(ExecError::DuplicateChild(id));
        }
        let child = Child {
            id: id.clone(),
            src,
            invoke,
            registry_key: options.registry_key,
            sync_snapshot: options.sync_snapshot,
        };
        self.snap.children.push(child.clone());
        self.s.journal.children.push(ChildUndo::Inserted);
        self.fx.push(Effect::Spawn(child));
        self.s.starts.push(id);
        self.changed = true;
        Ok(())
    }

    /// Stop child `id`: an [`Effect::Stop`], and no start if it was spawned
    /// in this macrostep (D17). Nothing if there is no such child.
    fn stop_child(&mut self, id: &ActorId) -> bool {
        if !self.remove_child(id) {
            return false;
        }
        self.s.starts.retain(|s| s != id);
        self.fx.push(Effect::Stop(id.clone()));
        true
    }

    /// Remove child `id` from the snapshot, journaled.
    pub(crate) fn remove_child(&mut self, id: &ActorId) -> bool {
        let Some(i) = self.snap.children.iter().position(|c| &c.id == id) else {
            return false;
        };
        let c = self.snap.children.remove(i);
        self.s.journal.children.push(ChildUndo::Removed(i, c));
        self.changed = true;
        true
    }

    /// Stop every child, in creation order.
    pub(crate) fn stop_children(&mut self) {
        while let Some(c) = self.snap.children.first() {
            let id = c.id.clone();
            self.stop_child(&id);
        }
    }

    /// Cancel every pending timer, in snapshot order.
    pub(crate) fn cancel_all_timers(&mut self) {
        for i in 0..self.snap.timers.len() {
            let key = self.snap.timers[i].key.clone();
            self.fx.push(Effect::Cancel(key));
        }
        while let Some(t) = self.snap.timers.pop() {
            let i = self.snap.timers.len();
            self.s.journal.timers.push(TimerUndo::Removed(i, t));
        }
    }

    /// Stop the children, cancel the timers and take `status`: a machine
    /// that failed (D16) or was stopped.
    pub(crate) fn shut_down(&mut self, status: Status) {
        self.stop_children();
        self.cancel_all_timers();
        self.snap.status = status;
        self.changed = true;
    }

    /// An unrecovered execution error: [`Status::Error`] with `err` (D16).
    pub(crate) fn fail(&mut self, err: ExecError<T::Error>) {
        self.shut_down(Status::Error);
        self.snap.error = Some(err);
    }

    /// Start the children spawned in this macrostep and not stopped since.
    /// Returns whether there were any.
    pub(crate) fn emit_starts(&mut self) -> bool {
        if self.s.starts.is_empty() {
            return false;
        }
        for id in self.s.starts.drain(..) {
            self.fx.push(Effect::Start(id));
        }
        true
    }

    /// Undo this macrostep's changes to the children.
    pub(crate) fn rollback_children(&mut self) {
        let j = &mut self.s.journal;
        while let Some(u) = j.children.pop() {
            match u {
                ChildUndo::Inserted => {
                    self.snap.children.pop();
                }
                ChildUndo::Removed(i, c) => self.snap.children.insert(i, c),
            }
        }
        if let Some(ids) = j.actor_ids.take() {
            self.snap.actor_ids = ids;
        }
        self.s.starts.clear();
    }
}

type ActorIds = Vec<(Arc<str>, u32)>;

/// The id of a new child: `id` if given (reserving its number when it is
/// shaped like a generated one and the child is spawned), otherwise the
/// next generated one for `src`. Not generic, so it compiles once.
#[inline(never)]
fn child_id(
    ids: &mut ActorIds,
    saved: &mut Option<ActorIds>,
    id: Option<ActorId>,
    invoked: bool,
    src: &str,
) -> ActorId {
    match id {
        Some(id) => {
            if !invoked {
                reserve_id(ids, saved, &id);
            }
            id
        }
        None => generate_id(ids, saved, src),
    }
}

fn save_actor_ids(ids: &ActorIds, saved: &mut Option<ActorIds>) {
    if saved.is_none() {
        *saved = Some(ids.clone());
    }
}

/// `"{prefix}:{n}"` with the next number for `prefix` (v6
/// `allocateChildId`).
fn generate_id(ids: &mut ActorIds, saved: &mut Option<ActorIds>, prefix: &str) -> ActorId {
    save_actor_ids(ids, saved);
    let n = match ids.iter_mut().find(|e| &*e.0 == prefix) {
        Some(e) => {
            e.1 += 1;
            e.1 - 1
        }
        None => {
            ids.push((Arc::from(prefix), 1));
            0
        }
    };
    ActorId::from(format!("{prefix}:{n}"))
}

/// An explicit id shaped like a generated one keeps the numbering past
/// it (v6 `reserveChildId`).
fn reserve_id(ids: &mut ActorIds, saved: &mut Option<ActorIds>, id: &ActorId) {
    let Some((prefix, n)) = id.as_str().rsplit_once(':') else {
        return;
    };
    if prefix.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return;
    }
    let Ok(n) = n.parse::<u32>() else {
        return;
    };
    save_actor_ids(ids, saved);
    match ids.iter_mut().find(|e| &*e.0 == prefix) {
        Some(e) => e.1 = e.1.max(n + 1),
        None => ids.push((Arc::from(prefix), n + 1)),
    }
}
