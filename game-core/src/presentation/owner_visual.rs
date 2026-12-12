//! Presentation-only reconciliation for the predicted network owner. Never feed the
//! residual back into Transform, Facing, or the post-input history used for replay.

use bevy::{ecs::lifecycle::Discard, prelude::*};
use game_engine::presentation::{PresentedTransform, RenderTransform};
use game_engine::rollback::{RenderSampleSystems, RollbackState};

use crate::{input::control::LocalPlayer, prediction::Snapshot};

/// Number of accepted owner packets that required a replay fallback or a teleport.
#[derive(Resource, Default, Debug)]
pub struct OwnerCorrectionStats {
    pub hard_corrections: u64,
}

const TELEPORT_DISTANCE: f32 = 4.0;
const HALF_LIFE_SECONDS: f32 = 0.08;
const REST_EPSILON: f32 = 0.0001;

#[derive(Component, Clone, Copy, Default)]
struct VisualOffset {
    translation: Vec3,
    yaw: f32,
}

fn short_arc(angle: f32) -> f32 {
    angle.sin().atan2(angle.cos())
}

pub(crate) fn is_teleport(previous: Vec3, next: Vec3) -> bool {
    previous.distance_squared(next) >= TELEPORT_DISTANCE * TELEPORT_DISTANCE
}

pub(crate) fn snap(commands: &mut Commands, entity: Entity, state: Snapshot) {
    commands.queue(move |world: &mut World| {
        let Ok(mut owner) = world.get_entity_mut(entity) else {
            return;
        };
        owner.remove::<VisualOffset>();
        if let Some(mut presented) = owner.get_mut::<PresentedTransform>() {
            let pose = state.sample();
            presented.set_sampled(pose, pose);
        }
    });
}

pub(crate) fn correct(
    commands: &mut Commands,
    entity: Entity,
    old_position: Vec3,
    old_yaw: f32,
    new: Snapshot,
    replay_gap: bool,
) {
    commands.queue(move |world: &mut World| {
        let Ok(mut owner) = world.get_entity_mut(entity) else {
            return;
        };
        if !owner.contains::<LocalPlayer>() {
            return;
        }
        let previous = owner.get::<VisualOffset>().copied().unwrap_or_default();
        let delta = old_position - new.translation;
        // Preserve the displayed pose even when several packets arrive before the
        // next fixed sample. Corrections compose; replacing the old residual pops.
        let next = VisualOffset {
            translation: previous.translation + delta,
            yaw: short_arc(previous.yaw + short_arc(old_yaw - new.yaw)),
        };
        let limit = TELEPORT_DISTANCE * TELEPORT_DISTANCE;
        let teleport = !next.translation.is_finite()
            || !next.yaw.is_finite()
            || delta.length_squared() >= limit
            || next.translation.length_squared() >= limit;
        if teleport {
            owner.remove::<VisualOffset>();
            if let Some(mut presented) = owner.get_mut::<PresentedTransform>() {
                let pose = RenderTransform::from_translation(new.translation).with_yaw(new.yaw);
                // Do not lerp through a teleport, including on a zero-fixed-step frame.
                presented.set_sampled(pose, pose);
            }
        } else if delta != Vec3::ZERO || old_yaw != new.yaw {
            owner.insert(next);
        }
        if replay_gap || teleport {
            let mut stats = world.resource_mut::<OwnerCorrectionStats>();
            stats.hard_corrections = stats.hard_corrections.saturating_add(1);
        }
    });
}

fn decay(
    mut commands: Commands,
    fixed: Res<Time<Fixed>>,
    mut owners: Query<(Entity, &mut VisualOffset, &mut PresentedTransform), With<LocalPlayer>>,
) {
    let factor = (-fixed.timestep().as_secs_f32() / HALF_LIFE_SECONDS).exp2();
    for (entity, mut residual, mut pose) in &mut owners {
        // The normal sampler has just written fresh, uncorrected endpoints.
        let mut prev = pose.prev;
        let mut curr = pose.curr;
        prev.correction = residual.translation.to_array();
        prev.yaw += residual.yaw;
        residual.translation *= factor;
        residual.yaw *= factor;
        if residual.translation.length_squared() <= REST_EPSILON * REST_EPSILON
            && residual.yaw.abs() <= REST_EPSILON
        {
            *residual = VisualOffset::default();
            commands.entity(entity).remove::<VisualOffset>();
        }
        curr.correction = residual.translation.to_array();
        curr.yaw += residual.yaw;
        pose.set_sampled(prev, curr);
    }
}

pub(crate) fn install(app: &mut App) {
    app.init_resource::<OwnerCorrectionStats>()
        .add_systems(FixedPostUpdate, decay.after(RenderSampleSystems))
        .add_observer(|on: On<Discard, LocalPlayer>, mut commands: Commands| {
            commands.entity(on.entity).try_remove::<VisualOffset>();
        });
}

#[cfg(test)]
mod tests;
