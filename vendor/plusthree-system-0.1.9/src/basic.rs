//! Async and callback actors (design §8).

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::time::Duration;

use plusthree_core::{Status, Target, TimerKey};

use crate::logic::{
    Action, Command, Cx, Delivery, Logic, LogicKind, Sent, Settlement, TaskFn, Universe,
};
use crate::persist::{PersistCx, PersistError};

/// What an async actor's snapshot looks like.
pub struct AsyncSnapshot<'a, U: Universe> {
    /// The status.
    pub status: Status,
    /// The output, once resolved.
    pub output: Option<&'a U::Output>,
    /// The error, once rejected.
    pub error: Option<&'a U::Error>,
}

/// The behavior of an [`AsyncActor`].
pub struct AsyncPlan<U: Universe> {
    /// Settle right after starting (a microtask in v6), as if the outside
    /// work finished at once. `None`: the host settles it with
    /// [`System::settle`](crate::System::settle).
    pub on_start: Option<Settlement<U>>,
    /// The logic's own timeout: reject with this error after the delay.
    pub timeout: Option<(Duration, U::Error)>,
    /// The outside work, run by the host when the actor starts
    /// ([`Notice::Task`](crate::Notice::Task)). Its result settles the actor.
    pub task: Option<TaskFn<U>>,
}

impl<U: Universe> Clone for AsyncPlan<U> {
    fn clone(&self) -> Self {
        AsyncPlan {
            on_start: self.on_start.clone(),
            timeout: self.timeout.clone(),
            task: self.task.clone(),
        }
    }
}

/// The key of an async actor's own timeout timer.
pub const ASYNC_TIMEOUT: &str = "xstate.async.timeout";

/// Async logic: active until its outside work resolves or rejects (v6
/// `fromPromise`). The system does no outside work; the host runs it (the
/// runtime polls a future) and reports the result with
/// [`System::settle`](crate::System::settle).
pub struct AsyncActor<U: Universe> {
    plan: AsyncPlan<U>,
    status: Status,
    output: Option<U::Output>,
    error: Option<U::Error>,
    snapshot: fn(AsyncSnapshot<'_, U>) -> U::Snapshot,
    persisted: Option<AsyncPersist<U>>,
}

/// How an [`AsyncActor`] persists its state.
pub type AsyncPersist<U> = Box<dyn Fn(AsyncSnapshot<'_, U>) -> <U as Universe>::Persisted + Send>;

/// How a [`CallbackActor`] persists its state.
pub type CallbackPersist<U> = Box<dyn Fn(Status) -> <U as Universe>::Persisted + Send>;

impl<U: Universe> AsyncActor<U> {
    /// A pending async actor. `snapshot` presents its state as a universe
    /// snapshot.
    pub fn new(plan: AsyncPlan<U>, snapshot: fn(AsyncSnapshot<'_, U>) -> U::Snapshot) -> Self {
        AsyncActor {
            plan,
            status: Status::Active,
            output: None,
            error: None,
            snapshot,
            persisted: None,
        }
    }

    /// Persist the actor with `f` (by default it cannot be persisted). A
    /// restored async actor starts over (v6 runs its body again, NOTES #15),
    /// so its persisted state is only what the format records.
    pub fn with_persist(mut self, f: AsyncPersist<U>) -> Self {
        self.persisted = Some(f);
        self
    }
}

impl<U: Universe> Logic<U> for AsyncActor<U> {
    fn kind(&self) -> LogicKind {
        LogicKind::Async
    }

    fn init(&mut self, cx: &mut Cx<'_, U>) {
        cx.report().publish = true;
    }

    fn start(&mut self, cx: &mut Cx<'_, U>) {
        cx.report().actions.push(Action::Builtin("@xstate.effect"));
        if let Some((delay, _)) = &self.plan.timeout {
            cx.push(Command::Schedule {
                key: TimerKey::Id(ASYNC_TIMEOUT.into()),
                delay: *delay,
            });
        }
        if let Some(s) = self.plan.on_start.clone() {
            cx.push(Command::Myself(Delivery::Settle(s)));
        }
        if let Some(f) = &self.plan.task {
            cx.push(Command::Task(f()));
        }
    }

    fn receive(&mut self, delivery: Delivery<U>, cx: &mut Cx<'_, U>) {
        if self.status != Status::Active {
            return;
        }
        match delivery {
            Delivery::Settle(Settlement::Resolve(o)) => {
                self.status = Status::Done;
                self.output = o;
                cx.report()
                    .actions
                    .push(Action::Builtin("@xstate.terminate"));
            }
            Delivery::Settle(Settlement::Reject(e)) => {
                self.status = Status::Error;
                self.error = Some(e);
                cx.report()
                    .actions
                    .push(Action::Builtin("@xstate.terminate"));
            }
            Delivery::Timer(_) => {
                // The timeout rejects through the mailbox, as v6's timeout
                // does: the rejection is the published macrostep.
                if let Some((_, e)) = &self.plan.timeout {
                    let e = e.clone();
                    cx.push(Command::Myself(Delivery::Settle(Settlement::Reject(e))));
                }
                return;
            }
            Delivery::Stop => {
                self.status = Status::Stopped;
                cx.report().actions.push(Action::Builtin("@xstate.cleanup"));
            }
            // An event changes nothing, but is a macrostep (as in v6).
            Delivery::Event(_) => {}
            _ => return,
        }
        cx.report().publish = true;
    }

    fn discard(&mut self) {
        self.status = Status::Stopped;
    }

    fn status(&self) -> Status {
        self.status
    }

    fn snapshot(&self) -> U::Snapshot {
        (self.snapshot)(AsyncSnapshot {
            status: self.status,
            output: self.output.as_ref(),
            error: self.error.as_ref(),
        })
    }

    fn output(&self) -> Option<U::Output> {
        self.output.clone()
    }

    fn error(&self) -> Option<U::Error> {
        self.error.clone()
    }

    fn has_timer(&self, key: &TimerKey) -> bool {
        matches!(key, TimerKey::Id(n) if n.as_str() == ASYNC_TIMEOUT)
    }

    fn persist(&self, cx: &PersistCx<'_, U>) -> Result<U::Persisted, PersistError> {
        match &self.persisted {
            Some(f) => Ok(f(AsyncSnapshot {
                status: self.status,
                output: self.output.as_ref(),
                error: self.error.as_ref(),
            })),
            None => Err(cx.error("no persisted form for this async logic")),
        }
    }
}

/// The body of a [`CallbackActor`] (v6 `fromCallback`).
pub trait Callback<U: Universe>: Send {
    /// The actor started; push events for the parent to `send_back`.
    fn start(&mut self, send_back: &mut Vec<U::Event>);
    /// The actor received `event`.
    fn receive(&mut self, event: &U::Event, send_back: &mut Vec<U::Event>);
}

/// Callback logic: a body that receives events and sends events back to
/// its parent. Each event sent back is first delivered to the callback
/// actor itself (`xstate.callback.sendBack`), which passes it to its
/// parent, as in v6.
pub struct CallbackActor<U: Universe> {
    body: Box<dyn Callback<U>>,
    status: Status,
    snapshot: fn(Status) -> U::Snapshot,
    persisted: Option<CallbackPersist<U>>,
}

impl<U: Universe> CallbackActor<U> {
    /// A callback actor running `body`. `snapshot` presents its status as a
    /// universe snapshot.
    pub fn new(body: Box<dyn Callback<U>>, snapshot: fn(Status) -> U::Snapshot) -> Self {
        CallbackActor {
            body,
            status: Status::Active,
            snapshot,
            persisted: None,
        }
    }

    /// Persist the actor with `f` (by default it cannot be persisted). A
    /// restored callback actor starts over (v6 runs the callback again,
    /// NOTES #15).
    pub fn with_persist(mut self, f: CallbackPersist<U>) -> Self {
        self.persisted = Some(f);
        self
    }

    fn send_back(cx: &mut Cx<'_, U>, events: Vec<U::Event>) {
        for e in events {
            cx.report().sent.push(Sent {
                to: Target::Myself,
                delivery: Delivery::SendBack(e.clone()),
                delay: None,
            });
            cx.push(Command::Myself(Delivery::SendBack(e)));
        }
    }
}

impl<U: Universe> Logic<U> for CallbackActor<U> {
    fn kind(&self) -> LogicKind {
        LogicKind::Callback
    }

    fn init(&mut self, cx: &mut Cx<'_, U>) {
        cx.report().publish = true;
    }

    fn start(&mut self, cx: &mut Cx<'_, U>) {
        cx.report().actions.push(Action::Builtin("@xstate.effect"));
        let mut out = Vec::new();
        self.body.start(&mut out);
        Self::send_back(cx, out);
    }

    fn receive(&mut self, delivery: Delivery<U>, cx: &mut Cx<'_, U>) {
        match delivery {
            Delivery::Event(e) => {
                let mut out = Vec::new();
                self.body.receive(&e, &mut out);
                Self::send_back(cx, out);
            }
            Delivery::SendBack(e) => {
                cx.report().actions.push(Action::Builtin("@xstate.sendTo"));
                cx.report().sent.push(Sent::now(Target::Parent, e.clone()));
                cx.push(Command::Send {
                    to: Target::Parent,
                    event: e,
                });
            }
            Delivery::Stop => {
                self.status = Status::Stopped;
                cx.report().actions.push(Action::Builtin("@xstate.cleanup"));
            }
            _ => return,
        }
        cx.report().publish = true;
    }

    fn discard(&mut self) {
        self.status = Status::Stopped;
    }

    fn status(&self) -> Status {
        self.status
    }

    fn snapshot(&self) -> U::Snapshot {
        (self.snapshot)(self.status)
    }

    fn output(&self) -> Option<U::Output> {
        None
    }

    fn error(&self) -> Option<U::Error> {
        None
    }

    fn persist(&self, cx: &PersistCx<'_, U>) -> Result<U::Persisted, PersistError> {
        match &self.persisted {
            Some(f) => Ok(f(self.status)),
            None => Err(cx.error("no persisted form for this callback logic")),
        }
    }
}
