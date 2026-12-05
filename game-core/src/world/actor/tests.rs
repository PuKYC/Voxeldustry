use std::time::Duration;

use bevy::time::TimeUpdateStrategy;
use game_engine::{
    identity::{StableIdPlugin, StableIdWorldExt},
    math::FixedPoint,
    residency::{ChunkReached, ResidencyPlugin},
    voxel::{LinearVelocity, MaxDepth, VoxTree, VoxelCollisionPlugin, VoxelPlugin, CHUNK_DEPTH},
};

use super::*;

#[derive(Component)]
struct TestActor;

struct Arena {
    app: App,
    root: Entity,
    body: BodyKey,
}

impl Arena {
    fn new() -> Self {
        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            StableIdPlugin,
            ResidencyPlugin::default(),
            VoxelPlugin::new(4 * 1024 * 1024),
            VoxelCollisionPlugin::default(),
            ActorAdmissionPlugin,
        ))
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO))
        .init_resource::<GenTable>()
        .init_resource::<PendingUnloads>()
        .init_resource::<StagedChunks>()
        .configure_sets(
            FixedUpdate,
            (GameTickSet::Residency, GameTickSet::WorldChunk).chain(),
        );
        app.finish();
        app.cleanup();
        app.update();
        let (root, id) = app.world_mut().spawn_stable((
            VoxVolume::new(FixedPoint::from_num(1)),
            VoxelCollider,
            RigidBody::Static,
        ));
        Self {
            app,
            root,
            body: BodyKey::new(id),
        }
    }

    fn resolve(&mut self, x: i32, state: GenState) {
        let key = ChunkKey::new(x, 0, 0);
        let world = self.app.world_mut();
        let mut volume = world.get_mut::<VoxVolume>(self.root).unwrap();
        if !volume.contains_chunk(&key) {
            volume.insert_chunk(key, VoxTree::new(MaxDepth::new(CHUNK_DEPTH)));
        }
        world
            .resource_mut::<GenTable>()
            .advance((self.body, key), state)
            .unwrap();
        world
            .resource_mut::<PinRequests>()
            .pin(0, 0, self.body, key, Residency::Data);
        world.write_message(ChunkReached {
            body: self.body,
            key,
            level: Residency::Data,
        });
    }

    fn step(&mut self) {
        let mut time = self.app.world_mut().resource_mut::<Time<Fixed>>();
        let dt = time.timestep();
        time.accumulate_overstep(dt);
        self.app.update();
    }

    fn actor(&mut self) -> Option<Entity> {
        let world = self.app.world_mut();
        world
            .query_filtered::<Entity, With<TestActor>>()
            .single(world)
            .ok()
    }
}

fn bounds() -> ActorFootprint {
    ActorFootprint::new(Vec3::splat(-0.2), Vec3::splat(0.2))
}

#[test]
fn spawn_waits_for_determined_data_and_a_real_physics_step() {
    let mut arena = Arena::new();
    let position = Vec3::splat(4.0);
    let request = ActorSpawnRequest::new(arena.body, bounds(), position, |world, at| {
        world
            .spawn((TestActor, Transform::from_translation(at)))
            .id()
    });
    arena
        .app
        .world_mut()
        .resource_mut::<ActorSpawnQueue>()
        .push(request);
    arena.step();
    assert!(
        arena.actor().is_none(),
        "a requested but missing chunk is not ready"
    );
    arena.resolve(0, GenState::Undetermined);
    arena.step();
    assert!(
        arena.actor().is_none(),
        "stale Data and a physics result cannot settle an unresolved chunk"
    );
    arena.resolve(0, GenState::Determined);
    arena.step();
    assert!(
        arena.actor().is_some(),
        "verified air is a valid spawn destination"
    );

    let position = Vec3::new(chunk_voxels_per_axis() as f32 + 4.0, 4.0, 4.0);
    arena.resolve(1, GenState::Determined);
    let request = ActorSpawnRequest::new(arena.body, bounds(), position, |world, at| {
        world
            .spawn((TestActor, Transform::from_translation(at)))
            .id()
    });
    arena
        .app
        .world_mut()
        .resource_mut::<ActorSpawnQueue>()
        .push(request);
    arena.app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(
        actor_count(&mut arena),
        1,
        "collider derivation is not a physics step"
    );
    arena.step();
    assert_eq!(actor_count(&mut arena), 1);
    arena.step();
    assert_eq!(actor_count(&mut arena), 2);
}

fn actor_count(arena: &mut Arena) -> usize {
    let world = arena.app.world_mut();
    world
        .query_filtered::<Entity, With<TestActor>>()
        .iter(world)
        .count()
}

#[test]
fn physics_cannot_cross_a_missing_intermediate_chunk() {
    let mut arena = Arena::new();
    arena.resolve(0, GenState::Determined);
    arena.resolve(2, GenState::Determined);
    arena.step();
    let at = Vec3::splat(4.0);
    let speed = 2.0 * chunk_voxels_per_axis() as f32
        / arena
            .app
            .world()
            .resource::<Time<Fixed>>()
            .timestep()
            .as_secs_f32();
    let actor = arena
        .app
        .world_mut()
        .spawn((
            TestActor,
            RigidBody::Dynamic,
            Collider::sphere(0.2),
            Transform::from_translation(at),
            BodyRef(arena.body),
            bounds(),
        ))
        .id();
    // Let Avian register the body, then apply identical impulses to the missing and ready paths.
    arena.step();
    let before = arena
        .app
        .world()
        .get::<Transform>(actor)
        .unwrap()
        .translation;
    arena
        .app
        .world_mut()
        .entity_mut(actor)
        .insert(LinearVelocity(Vec3::X * speed));
    arena.step();
    assert_eq!(
        arena
            .app
            .world()
            .get::<Transform>(actor)
            .unwrap()
            .translation,
        before
    );
    assert_eq!(
        *arena.app.world().get::<LinearVelocity>(actor).unwrap(),
        LinearVelocity::ZERO
    );

    arena.resolve(1, GenState::Determined);
    arena.step();
    arena
        .app
        .world_mut()
        .entity_mut(actor)
        .insert(LinearVelocity(Vec3::X * speed));
    arena.step();
    let after = arena
        .app
        .world()
        .get::<Transform>(actor)
        .unwrap()
        .translation;
    assert!(
        after.x > 2.0 * chunk_voxels_per_axis() as f32,
        "ready path was blocked: {after:?}"
    );
}
