use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bevy::time::TimeUpdateStrategy;
use game_engine::{
    identity::{StableIdPlugin, StableIdWorldExt},
    math::FixedPoint,
    residency::{ChunkReached, ResidencyPlugin, ResidencyTable},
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
        Self::new_with(|_| {})
    }

    fn new_with(setup: impl FnOnce(&mut App)) -> Self {
        let mut app = App::new();
        setup(&mut app);
        app.add_plugins((
            MinimalPlugins,
            StableIdPlugin,
            ResidencyPlugin::default(),
            VoxelPlugin::new(4 * 1024 * 1024),
            VoxelCollisionPlugin::default(),
            ActorAdmissionPlugin,
        ))
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO))
        .init_resource::<KeyedStateTable<ChunkPair, GenState>>()
        .init_resource::<PendingUnloads<(BodyKey, ChunkKey), crate::voxel::stream::PendingUnload>>()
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
            .resource_mut::<KeyedStateTable<ChunkPair, GenState>>()
            .advance((self.body, key), state)
            .unwrap();
        world
            .resource_mut::<PinRequests>()
            .pin(0, 0, self.body, key, Residency::Data);
        // 先让 Collect 为本测试的 pin 建立请求代次，再按该票号手工汇报到达。
        self.app.world_mut().run_schedule(FixedUpdate);
        let generation = self
            .app
            .world()
            .resource::<ResidencyTable>()
            .partition_generation(self.body, key);
        self.app.world_mut().write_message(ChunkReached {
            body: self.body,
            key,
            level: Residency::Data,
            generation,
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

fn counting_request(arena: &Arena, calls: Arc<AtomicUsize>) -> ActorSpawnRequest {
    ActorSpawnRequest::new(arena.body, bounds(), Vec3::splat(4.0), move |world, at| {
        calls.fetch_add(1, Ordering::SeqCst);
        world
            .spawn((TestActor, Transform::from_translation(at)))
            .id()
    })
}

#[derive(Resource, Default)]
struct FlipRoleAfterAdmission(bool);

fn flip_role_after_admission(
    mut flip: ResMut<FlipRoleAfterAdmission>,
    mut role: ResMut<crate::simulation_rules::SimulationRole>,
) {
    if !flip.0 {
        flip.0 = true;
        *role = crate::simulation_rules::SimulationRole::ClientReplica;
    }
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

#[test]
fn readonly_assembly_keeps_admission_facts_but_never_spawns_or_consumes() {
    let mut arena = Arena::new_with(|app| {
        app.insert_resource(crate::input::ReadOnlySession);
    });
    assert!(arena.app.world().contains_resource::<ActorSpawnQueue>());
    assert!(arena
        .app
        .world()
        .contains_resource::<ActorAdmissionConfig>());
    assert!(!arena.app.is_plugin_added::<ActorAdmissionSpawnPlugin>());

    let calls = Arc::new(AtomicUsize::new(0));
    let request = counting_request(&arena, calls.clone());
    arena
        .app
        .world_mut()
        .resource_mut::<ActorSpawnQueue>()
        .push(request);
    arena.resolve(0, GenState::Determined);
    arena.step();
    arena.step();

    assert_eq!(calls.load(Ordering::SeqCst), 0, "只读不得执行生成回调");
    assert_eq!(actor_count(&mut arena), 0);
    assert_eq!(
        arena
            .app
            .world()
            .resource::<ActorSpawnQueue>()
            .pending_len(),
        1,
        "只读不得消耗排队请求"
    );
}

#[test]
fn replica_assembly_keeps_admission_facts_but_never_spawns_or_consumes() {
    let mut arena = Arena::new_with(|app| {
        app.insert_resource(crate::simulation_rules::SimulationRole::ClientReplica);
    });
    assert!(arena.app.world().contains_resource::<ActorSpawnQueue>());
    assert!(arena
        .app
        .world()
        .contains_resource::<ActorAdmissionConfig>());
    assert!(!arena.app.is_plugin_added::<ActorAdmissionSpawnPlugin>());

    let calls = Arc::new(AtomicUsize::new(0));
    let request = counting_request(&arena, calls.clone());
    arena
        .app
        .world_mut()
        .resource_mut::<ActorSpawnQueue>()
        .push(request);
    arena.resolve(0, GenState::Determined);
    arena.step();
    arena.step();

    assert_eq!(calls.load(Ordering::SeqCst), 0, "副本不得执行生成回调");
    assert_eq!(actor_count(&mut arena), 0);
    assert_eq!(
        arena
            .app
            .world()
            .resource::<ActorSpawnQueue>()
            .pending_len(),
        1,
        "副本不得消耗排队请求"
    );
}

#[test]
fn queued_request_survives_role_transfer_and_resumes_only_for_authority() {
    let mut arena = Arena::new();
    assert!(arena.app.is_plugin_added::<ActorAdmissionSpawnPlugin>());
    let calls = Arc::new(AtomicUsize::new(0));
    let request = counting_request(&arena, calls.clone());
    arena
        .app
        .world_mut()
        .resource_mut::<ActorSpawnQueue>()
        .push(request);
    arena.resolve(0, GenState::Determined);

    arena
        .app
        .world_mut()
        .insert_resource(crate::simulation_rules::SimulationRole::ClientReplica);
    arena.step();
    arena.step();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "转副本后不得生成");
    assert_eq!(actor_count(&mut arena), 0);
    assert_eq!(
        arena
            .app
            .world()
            .resource::<ActorSpawnQueue>()
            .pending_len(),
        1
    );

    arena
        .app
        .world_mut()
        .insert_resource(crate::input::ReadOnlySession);
    arena.step();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "转只读后不得生成");
    assert_eq!(
        arena
            .app
            .world()
            .resource::<ActorSpawnQueue>()
            .pending_len(),
        1
    );

    arena
        .app
        .world_mut()
        .remove_resource::<crate::input::ReadOnlySession>();
    arena
        .app
        .world_mut()
        .insert_resource(crate::simulation_rules::SimulationRole::OfflineAuthority);
    arena.step();
    assert_eq!(calls.load(Ordering::SeqCst), 1, "恢复权威后应继续准入");
    assert_eq!(actor_count(&mut arena), 1);
    assert_eq!(
        arena
            .app
            .world()
            .resource::<ActorSpawnQueue>()
            .pending_len(),
        0
    );
}

#[test]
fn deferred_commit_rechecks_role_changed_after_ready_candidate() {
    let mut arena = Arena::new();
    arena
        .app
        .insert_resource(crate::simulation_rules::SimulationRole::OfflineAuthority);
    arena.app.init_resource::<FlipRoleAfterAdmission>();
    arena.app.add_systems(
        FixedUpdate,
        flip_role_after_admission.after(ActorAdmissionSet),
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let request = counting_request(&arena, calls.clone());
    arena
        .app
        .world_mut()
        .resource_mut::<ActorSpawnQueue>()
        .push(request);
    arena.resolve(0, GenState::Determined);

    arena.step();
    assert_eq!(
        *arena
            .app
            .world()
            .resource::<crate::simulation_rules::SimulationRole>(),
        crate::simulation_rules::SimulationRole::ClientReplica
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "排队后转权时延迟提交不得生成"
    );
    assert_eq!(actor_count(&mut arena), 0);
    assert_eq!(
        arena
            .app
            .world()
            .resource::<ActorSpawnQueue>()
            .pending_len(),
        1,
        "延迟提交因转权取消时不得消耗请求"
    );

    arena
        .app
        .world_mut()
        .insert_resource(crate::simulation_rules::SimulationRole::OfflineAuthority);
    arena.step();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(actor_count(&mut arena), 1);
    assert_eq!(
        arena
            .app
            .world()
            .resource::<ActorSpawnQueue>()
            .pending_len(),
        0
    );
}

#[test]
fn forbidden_roles_do_not_advance_timeout_or_consume_player_request() {
    let mut arena = Arena::new();
    // resolve 会运行一个权威 FixedUpdate 取得驻留代次，须在创建单步超时请求前完成。
    arena.resolve(0, GenState::Determined);
    let calls = Arc::new(AtomicUsize::new(0));
    let request = counting_request(&arena, calls.clone());
    let client = arena.app.world_mut().spawn_empty().id();
    let ticket = arena
        .app
        .world_mut()
        .resource_mut::<ActorSpawnQueue>()
        .begin_player(client, Some(1))
        .expect("fresh player request");
    arena
        .app
        .world_mut()
        .resource_mut::<ActorSpawnQueue>()
        .attach(ticket, request);

    arena
        .app
        .world_mut()
        .insert_resource(crate::simulation_rules::SimulationRole::ClientReplica);
    arena.step();
    arena.step();
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        arena
            .app
            .world()
            .resource::<ActorSpawnQueue>()
            .pending_len(),
        1,
        "副本不得推进超时或消耗请求"
    );

    arena
        .app
        .world_mut()
        .insert_resource(crate::input::ReadOnlySession);
    for _ in 0..4 {
        arena.step();
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        arena
            .app
            .world()
            .resource::<ActorSpawnQueue>()
            .pending_len(),
        1,
        "只读不得推进超时或消耗请求"
    );
}
