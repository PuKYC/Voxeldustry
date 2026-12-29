//! 本地和服务端权威玩家共用的胶囊、移动与起跳。

use bevy::prelude::*;
use game_engine::voxel::{
    CoefficientCombine, Collider, Friction, LinearVelocity, LockedAxes, PhysicsSystems,
    Restitution, RigidBody, ShapeCastConfig, SleepingDisabled, SpatialQuery, SpatialQueryFilter,
};

use super::{Facing, GameplaySet, Velocity};
use crate::actor::abilities::JUMP_SIGNAL;
use crate::actor::MoveDirection;
use crate::world::actor::ActorFootprint;
use game_engine::actor::{ActorEffect, ActorEffects, ActorInstance, ActorRuntime, MovementIntent};

const PLAYER_CAPSULE_RADIUS: f32 = 0.35;
const PLAYER_CAPSULE_LENGTH: f32 = 1.0;
const PLAYER_CAPSULE_HEIGHT: f32 = PLAYER_CAPSULE_LENGTH + 2.0 * PLAYER_CAPSULE_RADIUS;
const CAPSULE_OFFSET: Vec3 = Vec3::new(0.0, PLAYER_CAPSULE_HEIGHT * 0.5, 0.0);

const MOVE_SPEED: f32 = 6.5;
const VELOCITY_RESPONSE: f32 = 40.0;
const JUMP_SPEED: f32 = 5.5;
const GROUND_CAST_DISTANCE: f32 = 0.18;

/// 脚底原点之上的胶囊子实体，地面探测需要排除它。
#[derive(Component, Clone, Copy, Debug)]
pub(crate) struct PlayerCollider(pub(crate) Entity);

/// 与胶囊尺寸一致的区块准入范围，原点在脚底。
pub(crate) fn player_footprint() -> ActorFootprint {
    let r = PLAYER_CAPSULE_RADIUS;
    ActorFootprint::new(
        Vec3::new(-r, 0.0, -r),
        Vec3::new(r, PLAYER_CAPSULE_HEIGHT, r),
    )
}

/// 给已有的玩家装上刚体和胶囊，保留 Transform 的脚底原点。
pub(crate) fn attach_player_capsule(world: &mut World, player: Entity) {
    let collider = world
        .spawn((
            Collider::capsule(PLAYER_CAPSULE_RADIUS, PLAYER_CAPSULE_LENGTH),
            // 零摩擦且取 Min，避免墙面摩擦抵消重力；水平减速由控制器负责。
            Friction::ZERO.with_combine_rule(CoefficientCombine::Min),
            Restitution::ZERO.with_combine_rule(CoefficientCombine::Min),
            Transform::from_translation(CAPSULE_OFFSET),
            ChildOf(player),
        ))
        .id();
    world.entity_mut(player).insert((
        RigidBody::Dynamic,
        LockedAxes::ROTATION_LOCKED,
        // 直接写 LinearVelocity 不会唤醒休眠刚体。
        SleepingDisabled,
        LinearVelocity::ZERO,
        PlayerCollider(collider),
    ));
}

/// Solver and chunk guard have committed the authoritative motion before this set runs.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PhysicsPlayerOutput;

pub(crate) struct PhysicsPlayerPlugin;

impl PhysicsPlayerPlugin {
    pub(crate) fn install(app: &mut App) {
        if !app.is_plugin_added::<Self>() {
            app.add_plugins(Self);
        }
    }
}

impl Plugin for PhysicsPlayerPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(
            FixedUpdate,
            drive_physics_player.in_set(GameplaySet::Motion),
        )
        .configure_sets(
            FixedPostUpdate,
            PhysicsPlayerOutput.after(PhysicsSystems::Writeback),
        )
        .add_systems(
            FixedPostUpdate,
            sync_player_velocity
                .in_set(PhysicsPlayerOutput)
                .run_if(crate::simulation_rules::gate::healthy),
        );
    }
}

fn sync_player_velocity(
    mut players: Query<(&LinearVelocity, &mut Velocity), With<PlayerCollider>>,
) {
    for (linear, mut logical) in &mut players {
        if logical.linear != linear.0 {
            logical.linear = linear.0;
        }
    }
}

type PhysicsPlayers<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static ActorInstance,
        Option<&'static MoveDirection>,
        Option<&'static Facing>,
        &'static PlayerCollider,
        &'static Transform,
        &'static mut LinearVelocity,
    ),
    Without<super::death::PendingDespawn>,
>;

fn drive_physics_player(
    time: Res<Time<Fixed>>,
    runtime: Option<Res<ActorRuntime>>,
    effects: Option<Res<ActorEffects>>,
    spatial_query: SpatialQuery,
    colliders: Query<&Collider>,
    mut players: PhysicsPlayers,
) {
    let blend = (VELOCITY_RESPONSE * time.delta_secs()).clamp(0.0, 1.0);
    if blend == 0.0 {
        return;
    }
    let Some(runtime) = runtime else {
        return;
    };
    let mut items: Vec<_> = players.iter_mut().collect();
    items.sort_by_key(|(entity, ..)| *entity);
    for (entity, actor, direction, facing, collider, transform, mut linear) in items {
        if actor.fault().is_some() || actor.is_dead(&runtime) {
            linear.x = 0.;
            linear.z = 0.;
            continue;
        }
        let yaw = facing.map_or(0.0, |facing| facing.yaw);
        let axis = if matches!(
            actor.movement(),
            MovementIntent::Run | MovementIntent::Fly | MovementIntent::Swim
        ) {
            direction.map_or(Vec2::ZERO, |d| d.axis)
        } else {
            Vec2::ZERO
        };
        let modifiers = actor.modifiers();
        let speed = modifiers.final_speed(MOVE_SPEED);
        let axis3 = Vec3::new(axis.x, 0.0, -axis.y);
        let target = Quat::from_rotation_y(yaw) * axis3.clamp_length_max(1.0) * speed;
        linear.x += (target.x - linear.x) * blend;
        linear.z += (target.z - linear.z) * blend;

        let jumped = effects.as_deref().is_some_and(|effects| {
            effects.effects().iter().any(|&(target, effect)| {
                target == entity
                    && matches!(effect, ActorEffect::Signal(signal) if signal == JUMP_SIGNAL)
            })
        });
        if jumped
            && linear.y <= 0.1
            && colliders.get(collider.0).is_ok_and(|shape| {
                is_grounded(
                    &spatial_query,
                    shape,
                    transform.translation,
                    entity,
                    collider.0,
                )
            })
        {
            linear.y = JUMP_SPEED;
        }
    }
}

fn is_grounded(
    spatial_query: &SpatialQuery,
    shape: &Collider,
    feet: Vec3,
    player: Entity,
    collider: Entity,
) -> bool {
    spatial_query
        .cast_shape(
            shape,
            feet + CAPSULE_OFFSET,
            Quat::IDENTITY,
            Dir3::NEG_Y,
            &ShapeCastConfig::from_max_distance(GROUND_CAST_DISTANCE),
            &SpatialQueryFilter::from_excluded_entities([player, collider]),
        )
        // normal1 是地形表面的外法线；侧壁不算落地。
        .is_some_and(|hit| hit.normal1.y > 0.5)
}
