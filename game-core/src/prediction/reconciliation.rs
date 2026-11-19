//! Owner correction. Server tick orders packets; input_tick indexes *client* history.

use bevy::{ecs::lifecycle::Discard, prelude::*};
use game_engine::input::tick_delta;
use game_engine::rollback::{RenderHistory, RenderPolicy, RollbackState, StateHistory};

use super::{LocalMotionPlugin, Snapshot};
use crate::gameplay::{Facing, Velocity};
use crate::input::{control::LocalPlayer, snapshot::InputBuffer, SimulationTick};
use crate::net::{AuthoritativeSnapshot, BindLocalPlayerSet, OwnerInputAck};

#[derive(Component, Clone, Copy)]
struct AppliedAuthority {
    server_tick: u32,
    input_tick: Option<u32>,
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
    let mut current = baseline;
    let mut verified = base_tick;
    for (tick, input) in inputs
        .inputs_from(base_tick.wrapping_add(1))
        .take_while(|(t, _)| tick_delta(now, *t) >= 0)
    {
        if verified.wrapping_add(1) != tick {
            break;
        }
        current = current.step(&input, dt);
        history.insert(tick, current);
        verified = tick;
    }
    if verified == now {
        (current, Correction::Replayed)
    } else {
        *history = StateHistory::new(history.capacity());
        history.insert(now, baseline);
        (baseline, Correction::Snapped)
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
        // Pose and ack replicate independently. Never attach a watermark from a different
        // sample, even if newer. The pose's own anchor remains usable while waiting.
        let advance = advance.filter(|a| {
            a.pose_tick == packet.tick
                && tick_delta(now.0, a.input_tick) >= 0
                && packet
                    .input_tick
                    .is_none_or(|t| tick_delta(a.input_tick, t) > 0)
        });
        let input_tick = advance.map(|a| a.input_tick).or(packet.input_tick);
        if render.policy != RenderPolicy::Predicted
            || last.is_some_and(|p| {
                tick_delta(packet.tick, p.server_tick) < 0
                    || (packet.tick == p.server_tick
                        && advance.is_none_or(|a| {
                            p.input_tick
                                .is_some_and(|t| tick_delta(a.input_tick, t) <= 0)
                        }))
                    || p.input_tick.is_some_and(|previous| {
                        input_tick.is_none_or(|ack| tick_delta(ack, previous) < 0)
                    })
            })
            || input_tick.is_some_and(|ack| tick_delta(now.0, ack) < 0)
            || !packet.state.translation.is_finite()
            || !packet.state.velocity.is_finite()
            || !packet.state.yaw.is_finite()
        {
            continue;
        }
        let initial_base = last.map_or_else(
            || {
                inputs
                    .first_recorded_tick()
                    .map_or(now.0, |tick| tick.wrapping_sub(1))
            },
            |p| p.initial_base,
        );
        let (state, correction) = rewrite(
            &mut render.history,
            inputs,
            input_tick.unwrap_or(initial_base),
            now.0,
            packet.state,
            fixed.timestep().as_secs_f32(),
        );
        crate::presentation::owner_visual::correct(
            &mut commands,
            entity,
            transform.translation,
            facing.yaw,
            state,
            correction == Correction::Snapped,
        );
        transform.translation = state.translation;
        velocity.linear = state.velocity;
        facing.yaw = state.yaw; // pitch is a local view parameter, not a movement state.
        commands.entity(entity).insert(AppliedAuthority {
            server_tick: packet.tick,
            input_tick,
            initial_base,
        });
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
