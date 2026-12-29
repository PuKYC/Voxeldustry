//! Spawn the authority's streamed avatar only after the normal actor admission checks.

use bevy::prelude::*;
use bevy_replicon::prelude::{AuthorizedClient, Replicated};
use game_engine::{
    aoi::AoiObserver,
    body_key::BodyKey,
    identity::{StableEntityIndex, StableIdWorldExt},
    spatial::Size,
    voxel::{RigidBody, VoxVolume, VoxelCollider},
};

use super::{
    ControlledBy, Facing, Incoming, InputSourceId, NetworkPlayer, StableEntityId, Velocity,
};
use crate::{
    gameplay::physics_player::{attach_player_capsule, player_footprint, PhysicsPlayerPlugin},
    input::ReadOnlySession,
    presentation::payload::PresentationState,
    privacy::PerceptionMask,
    static_data::prototype::{Prototype, PROTOTYPE_PLAYER},
    world::actor::{ActorAdmissionConfig, ActorSpawnQueue, ActorSpawnRequest},
};
use game_engine::actor::ActorRuntime;

pub(super) fn install(app: &mut App) {
    PhysicsPlayerPlugin::install(app);
    app.add_observer(cancel_pending_avatar);
}

fn cancel_pending_avatar(
    removed: On<Remove, AuthorizedClient>,
    mut queue: Option<ResMut<ActorSpawnQueue>>,
) {
    if let Some(queue) = queue.as_deref_mut() {
        queue.cancel_player(removed.entity);
    }
}

/// Queue one avatar for an authorized connection in a running streaming world.
///
/// Call after world startup with the target static terrain body's key and an approximate
/// surface position. Returns the reserved ID for the session to assign to the owner;
/// the entity does not exist until the live ground and collision are ready. Returns
/// `None` for invalid terrain/connection, another avatar or request for this connection,
/// or a world without streaming network authority. Revoking authorization cancels the intent.
/// The host still owns disconnect/respawn policy for admitted avatars.
pub fn queue_streamed_player(
    world: &mut World,
    client: Entity,
    source: InputSourceId,
    body: BodyKey,
    surface_estimate: Vec3,
) -> Option<StableEntityId> {
    if !world.contains_resource::<Incoming>()
        || !world.contains_resource::<ActorSpawnQueue>()
        || world.contains_resource::<ReadOnlySession>()
        || crate::world::modules::module_role_from_world(world)
            != game_engine::modules::ModuleRole::Authority
        || !surface_estimate.is_finite()
        || !has_static_terrain(world, body)
        || world.get::<AuthorizedClient>(client).is_none()
        || has_avatar(world, client)
    {
        return None;
    }
    let timeout_ticks = world
        .get_resource::<ActorAdmissionConfig>()
        .copied()
        .unwrap_or_default()
        .player_timeout_ticks;

    let ticket = world
        .resource_mut::<ActorSpawnQueue>()
        .begin_player(client, timeout_ticks)?;
    let id = world.allocate_stable_id();
    let request = ActorSpawnRequest::try_new(
        body,
        player_footprint(),
        surface_estimate,
        move |world, at| {
            if world.get::<AuthorizedClient>(client).is_none() || has_avatar(world, client) {
                return None;
            }
            Some(spawn_avatar(world, client, source, id, at))
        },
    )
    .while_alive(client)
    .on_ground();
    world
        .resource_mut::<ActorSpawnQueue>()
        .attach(ticket, request);
    Some(id)
}

fn has_static_terrain(world: &World, body: BodyKey) -> bool {
    world
        .get_resource::<StableEntityIndex>()
        .and_then(|index| index.entity(body.stable_id()))
        .is_some_and(|root| {
            matches!(world.get::<RigidBody>(root), Some(RigidBody::Static))
                && world.get::<VoxVolume>(root).is_some()
                && world.get::<VoxelCollider>(root).is_some()
        })
}

fn has_avatar(world: &mut World, client: Entity) -> bool {
    world
        .query::<&NetworkPlayer>()
        .iter(world)
        .any(|p| p.client == client)
}

fn spawn_avatar(
    world: &mut World,
    client: Entity,
    source: InputSourceId,
    id: StableEntityId,
    feet: Vec3,
) -> Entity {
    let entity = world
        .spawn((
            Replicated,
            id,
            NetworkPlayer { client },
            Transform::from_translation(feet),
            Facing::default(),
            Velocity { linear: Vec3::ZERO },
            Size(None),
            AoiObserver::new(80.0),
            PerceptionMask(0b0001),
            Prototype::new(PROTOTYPE_PLAYER),
            PresentationState::idle(),
        ))
        .id();
    let archetype = world
        .get_resource::<ActorRuntime>()
        .and_then(|runtime| runtime.archetype_id("streamed_player"))
        .expect("streamed_player archetype requires ActorRuntime");
    crate::actor::attach_actor(world, entity, archetype)
        .expect("attach streamed player actor instance");
    world.entity_mut(entity).insert((
        ControlledBy { source },
        game_engine::input::PlayerInput::default(),
        crate::actor::MoveDirection::default(),
        crate::actor::LookDelta::default(),
        crate::input::ActorInputCaps::default(),
    ));
    world.resource_mut::<StableEntityIndex>().insert(id, entity);
    attach_player_capsule(world, entity);
    crate::gameplay::survival::attach_survival_if_enabled(world, entity);
    entity
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        gameplay::survival::{Hunger, SurvivalDefaults},
        privacy::ExactHealth,
    };

    #[test]
    fn admitted_avatar_gets_survival_defaults() {
        let mut app = App::new();
        app.add_plugins(game_engine::identity::StableIdPlugin);
        crate::actor::ensure_actor_plugin(&mut app);
        let world = app.world_mut();
        world.init_resource::<SurvivalDefaults>();
        let client = world.spawn_empty().id();
        let id = world.allocate_stable_id();
        let avatar = spawn_avatar(world, client, InputSourceId(1), id, Vec3::ZERO);
        assert!(world.get::<ExactHealth>(avatar).unwrap().current > 0);
        assert!(world.get::<Hunger>(avatar).unwrap().current() > 0);
    }
}
