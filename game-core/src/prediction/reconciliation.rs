//! Owner correction. Server tick orders packets; input_tick indexes *client* history.

use bevy::{ecs::lifecycle::Discard, prelude::*};
use game_engine::input::{tick_delta, PlayerInput};
use game_engine::rollback::{RenderHistory, RenderPolicy, RollbackState, StateHistory};

use super::{
    motion_replay_contract, restrict_to_replay_fields, LocalMotionPlugin, Snapshot,
    MOTION_DECISIONS_DEPENDENCY, MOTION_REPLAY_CONTRACT,
};
use crate::gameplay::{Facing, Velocity};
use crate::input::{control::LocalPlayer, snapshot::InputBuffer, SimulationTick};
use crate::net::{
    set_owner_motion, AuthoritativeSnapshot, AvatarMotion, BindLocalPlayerSet, OwnerInputAck,
};
use crate::presentation::owner_visual;

// Authority carries a pose, not a new Actor timeline. Retain the actual decisions so
// correcting that pose never dispatches requests, advances timers or publishes effects twice.
#[derive(Component)]
pub(crate) struct MotionHistory(StateHistory<MotionFrame>);
impl Default for MotionHistory {
    fn default() -> Self {
        Self(StateHistory::new(MOTION_REPLAY_CONTRACT.history_capacity))
    }
}
#[derive(Clone, Copy)]
struct MotionFrame {
    axis: Vec2,
    speed: f32,
    look: crate::actor::LookDelta,
}

impl MotionFrame {
    fn is_finite(self) -> bool {
        self.axis.is_finite()
            && self.speed.is_finite()
            && self.look.yaw.to_num::<f32>().is_finite()
            && self.look.pitch.to_num::<f32>().is_finite()
    }
}

fn record_motion(
    tick: Res<SimulationTick>,
    runtime: Option<Res<super::ActorRuntime>>,
    mut owners: Query<
        (
            &super::ActorInstance,
            &super::MoveDirection,
            &crate::actor::LookDelta,
            &mut MotionHistory,
        ),
        With<LocalPlayer>,
    >,
) {
    let Some(runtime) = runtime else { return };
    if MOTION_REPLAY_CONTRACT.validate_pure_replay().is_err() {
        return;
    }
    for (actor, direction, look, mut history) in &mut owners {
        if MOTION_REPLAY_CONTRACT
            .validate_history_capacity(history.0.capacity())
            .is_err()
        {
            continue;
        }
        let (axis, speed) = super::actor_motion(actor, &runtime, Some(direction));
        let frame = MotionFrame {
            axis,
            speed,
            look: *look,
        };
        if frame.is_finite() {
            history.0.insert(tick.0, frame);
        }
    }
}

#[derive(Component, Clone, Copy)]
struct AppliedAuthority {
    server_tick: u32,
    input_tick: Option<u32>,
    motion: AvatarMotion,
    // When the server hasn't consumed any input, replay from the start of this possession,
    // not server tick zero (a player can join an already-running session).
    initial_base: u32,
}

#[cfg(test)]
mod tests;

#[derive(Debug, PartialEq)]
enum Correction {
    Replayed,
    Snapped,
}

/// Replace the post-input baseline, then rewrite each subsequent post-input state.
/// Never replay a partial sequence over a hole: take the authoritative position at
/// the current local tick and wait for an acknowledgment inside our retained window.
fn reset_history(history: &mut StateHistory<Snapshot>, now: u32, baseline: Snapshot) {
    *history = StateHistory::new(history.capacity());
    if baseline.is_finite() {
        history.insert(now, baseline);
    }
}

fn rewrite(
    history: &mut StateHistory<Snapshot>,
    inputs: &InputBuffer,
    base_tick: u32,
    now: u32,
    baseline: Snapshot,
    dt: f32,
    decisions: Option<&MotionHistory>,
) -> (Snapshot, Correction) {
    if MOTION_REPLAY_CONTRACT
        .validate(dt, history.capacity())
        .is_err()
        || decisions.is_some_and(|d| {
            MOTION_REPLAY_CONTRACT
                .validate_history_capacity(d.0.capacity())
                .is_err()
        })
        || !baseline.is_finite()
    {
        reset_history(history, now, baseline);
        return (baseline, Correction::Snapped);
    }
    let max_steps = history
        .capacity()
        .min(MOTION_REPLAY_CONTRACT.history_capacity)
        .min(decisions.map_or(usize::MAX, |d| d.0.capacity()));
    history.truncate_after(base_tick);
    history.insert(base_tick, baseline);
    let (state, correction) = replay_inputs(
        inputs,
        base_tick,
        now,
        baseline,
        max_steps,
        |tick, s, input| {
            let next = if let Some(history) = decisions {
                let frame = *history.0.get(tick)?;
                if !frame.is_finite() {
                    return None;
                }
                let yaw = s.with_delta(frame.look).yaw;
                if !yaw.is_finite() {
                    return None;
                }
                let (translation, velocity) = super::integrate_axis(
                    s.translation,
                    s.velocity,
                    yaw,
                    frame.axis,
                    frame.speed,
                    super::ACCEL,
                    dt,
                );
                Snapshot {
                    translation,
                    velocity,
                    yaw,
                }
            } else {
                s.step(&input, dt)
            };
            if !next.is_finite() {
                return None;
            }
            history.insert(tick, next);
            Some(next)
        },
    );
    if correction == Correction::Snapped {
        reset_history(history, now, baseline);
    }
    (state, correction)
}

fn replay_inputs(
    inputs: &InputBuffer,
    base_tick: u32,
    now: u32,
    baseline: Snapshot,
    max_steps: usize,
    mut step: impl FnMut(u32, Snapshot, PlayerInput) -> Option<Snapshot>,
) -> (Snapshot, Correction) {
    if !baseline.is_finite() {
        return (baseline, Correction::Snapped);
    }
    let mut current = baseline;
    let mut verified = base_tick;
    let mut steps = 0usize;
    for (tick, input) in inputs
        .inputs_from(base_tick.wrapping_add(1))
        .take_while(|(t, _)| tick_delta(now, *t) >= 0)
    {
        if verified.wrapping_add(1) != tick || steps >= max_steps {
            break;
        }
        let Some(next) = step(tick, current, input) else {
            break;
        };
        if !next.is_finite() {
            break;
        }
        current = next;
        verified = tick;
        steps += 1;
    }
    if verified == now {
        (current, Correction::Replayed)
    } else {
        (baseline, Correction::Snapped)
    }
}

mod authority;
use authority::accept_authority;

impl AppliedAuthority {
    fn replay(
        self,
        inputs: &InputBuffer,
        history: &mut StateHistory<Snapshot>,
        baseline: Snapshot,
        now: u32,
        dt: f32,
        decisions: Option<&MotionHistory>,
    ) -> (Snapshot, Correction) {
        let Some(contract) = motion_replay_contract(self.motion) else {
            reset_history(history, now, baseline);
            return (baseline, Correction::Snapped);
        };
        if contract.validate(dt, history.capacity()).is_err()
            || decisions
                .is_some_and(|d| contract.validate_history_capacity(d.0.capacity()).is_err())
            || !baseline.is_finite()
            || (contract.requires_dependency(MOTION_DECISIONS_DEPENDENCY) && decisions.is_none())
        {
            reset_history(history, now, baseline);
            return (baseline, Correction::Snapped);
        }
        let base_tick = self.input_tick.unwrap_or(self.initial_base);
        let max_steps = history
            .capacity()
            .min(contract.history_capacity)
            .min(decisions.map_or(usize::MAX, |d| d.0.capacity()));
        let (state, correction) = match self.motion {
            AvatarMotion::Planar => {
                rewrite(history, inputs, base_tick, now, baseline, dt, decisions)
            }
            AvatarMotion::ServerOnly => {
                // The client has no reproducible solver/terrain state at this input boundary.
                let (state, correction) = replay_inputs(
                    inputs,
                    base_tick,
                    now,
                    baseline,
                    max_steps,
                    |tick, state, input| {
                        let next = if let Some(h) = decisions {
                            let frame = *h.0.get(tick)?;
                            if !frame.is_finite() {
                                return None;
                            }
                            state.with_delta(frame.look)
                        } else {
                            state.with_look(&input)
                        };
                        next.is_finite().then_some(next)
                    },
                );
                if correction == Correction::Snapped {
                    reset_history(history, now, baseline);
                }
                (state, correction)
            }
        };
        let state = restrict_to_replay_fields(contract, baseline, state);
        if !state.is_finite() {
            reset_history(history, now, baseline);
            return (baseline, Correction::Snapped);
        }
        (state, correction)
    }
}

type OwnerQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static AuthoritativeSnapshot,
        Option<&'static OwnerInputAck>,
        Option<&'static AppliedAuthority>,
        &'static InputBuffer,
        Option<&'static MotionHistory>,
        &'static mut RenderHistory<Snapshot>,
        &'static mut Transform,
        &'static mut Velocity,
        &'static mut Facing,
    ),
    With<LocalPlayer>,
>;

fn reconcile_owner(
    mut commands: Commands,
    now: Res<SimulationTick>,
    fixed: Res<Time<Fixed>>,
    mut owners: OwnerQuery,
) {
    for (
        entity,
        packet,
        advance,
        last,
        inputs,
        decisions,
        mut render,
        mut transform,
        mut velocity,
        mut facing,
    ) in &mut owners
    {
        if render.policy != RenderPolicy::Predicted {
            continue;
        }
        let Some(sample) = accept_authority(packet, advance, last, inputs, now.0) else {
            continue;
        };
        let mode_changed = last.is_some_and(|p| p.motion != sample.motion);
        let (state, correction) = sample.replay(
            inputs,
            &mut render.history,
            packet.state,
            now.0,
            fixed.timestep().as_secs_f32(),
            decisions,
        );
        let old_position = transform.translation;
        if sample.motion == AvatarMotion::Planar {
            owner_visual::correct(
                &mut commands,
                entity,
                old_position,
                facing.yaw,
                state,
                correction == Correction::Snapped,
            );
        } else if mode_changed
            || correction == Correction::Snapped
            || owner_visual::is_teleport(old_position, state.translation)
        {
            reset_history(&mut render.history, now.0, state);
            owner_visual::snap(&mut commands, entity, state);
        }
        transform.translation = state.translation;
        velocity.linear = state.velocity;
        facing.yaw = state.yaw; // Pitch stays local, including when position is server-only.
        let mut owner = commands.entity(entity);
        if last.is_none() || mode_changed {
            set_owner_motion(&mut owner, sample.motion);
        }
        owner.insert(sample);
    }
}

/// Client role: accept authority after owner binding and before any new fixed steps.
/// Normal input, facing, and history collection are supplied by the game profile.
pub struct NetPredictionPlugin;
impl Plugin for NetPredictionPlugin {
    fn build(&self, app: &mut App) {
        LocalMotionPlugin::install(app);
        app.add_systems(
            FixedUpdate,
            record_motion.in_set(crate::gameplay::GameplaySet::Motion),
        );
        crate::presentation::owner_visual::install(app);
        app.add_systems(PreUpdate, reconcile_owner.after(BindLocalPlayerSet));
        // Rebinding an existing entity to a new input source replaces LocalPlayer
        // without removing it. Its new input history needs a fresh authority cursor.
        app.add_observer(|on: On<Discard, LocalPlayer>, mut commands: Commands| {
            commands.entity(on.entity).try_remove::<AppliedAuthority>();
        });
    }
}
