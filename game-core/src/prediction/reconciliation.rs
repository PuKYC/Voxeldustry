//! Owner correction. Server tick orders packets; input_tick indexes *client* history.

use bevy::{ecs::lifecycle::Discard, prelude::*};
use game_engine::input::{tick_delta, PlayerInput};
use game_engine::rollback::{RenderHistory, RenderPolicy, RollbackState, StateHistory};

use super::{LocalMotionPlugin, Snapshot};
use crate::gameplay::{Facing, Velocity};
use crate::input::{control::LocalPlayer, snapshot::InputBuffer, SimulationTick};
use crate::net::{
    set_owner_motion, AuthoritativeSnapshot, AvatarMotion, BindLocalPlayerSet, OwnerInputAck,
};
use crate::presentation::owner_visual;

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
fn rewrite(
    history: &mut StateHistory<Snapshot>,
    inputs: &InputBuffer,
    base_tick: u32,
    now: u32,
    baseline: Snapshot,
    dt: f32,
) -> (Snapshot, Correction) {
    history.truncate_after(base_tick);
    history.insert(base_tick, baseline);
    let (state, correction) = replay_inputs(inputs, base_tick, now, baseline, |tick, s, input| {
        let next = s.step(&input, dt);
        history.insert(tick, next);
        next
    });
    if correction == Correction::Snapped {
        *history = StateHistory::new(history.capacity());
        history.insert(now, baseline);
    }
    (state, correction)
}

fn replay_inputs(
    inputs: &InputBuffer,
    base_tick: u32,
    now: u32,
    baseline: Snapshot,
    mut step: impl FnMut(u32, Snapshot, PlayerInput) -> Snapshot,
) -> (Snapshot, Correction) {
    let mut current = baseline;
    let mut verified = base_tick;
    for (tick, input) in inputs
        .inputs_from(base_tick.wrapping_add(1))
        .take_while(|(t, _)| tick_delta(now, *t) >= 0)
    {
        if verified.wrapping_add(1) != tick {
            break;
        }
        current = step(tick, current, input);
        verified = tick;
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
    ) -> (Snapshot, Correction) {
        let base_tick = self.input_tick.unwrap_or(self.initial_base);
        match self.motion {
            AvatarMotion::Planar => rewrite(history, inputs, base_tick, now, baseline, dt),
            AvatarMotion::ServerOnly => {
                // The client has no reproducible solver/terrain state at this input boundary.
                replay_inputs(inputs, base_tick, now, baseline, |_, state, input| {
                    state.with_look(&input)
                })
            }
        }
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
        } else if mode_changed || owner_visual::is_teleport(old_position, state.translation) {
            render.history = StateHistory::new(render.history.capacity());
            render.history.insert(now.0, state);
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
        crate::presentation::owner_visual::install(app);
        app.add_systems(PreUpdate, reconcile_owner.after(BindLocalPlayerSet));
        // Rebinding an existing entity to a new input source replaces LocalPlayer
        // without removing it. Its new input history needs a fresh authority cursor.
        app.add_observer(|on: On<Discard, LocalPlayer>, mut commands: Commands| {
            commands.entity(on.entity).try_remove::<AppliedAuthority>();
        });
    }
}
