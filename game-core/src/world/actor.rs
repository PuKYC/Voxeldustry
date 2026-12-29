//! Admission for actors in streamed terrain. A residency request is not permission to enter.
//!
//! Actors are top-level entities on the origin-aligned terrain body. Their supplied bounds must
//! enclose the collider in every allowed pose. Spawn callbacks run only after admission; they
//! must spawn the actor at the accepted position rather than at the original request position.

#[cfg(feature = "physics")]
mod physics;
mod placement;
#[cfg(all(test, feature = "physics"))]
mod tests;

use std::collections::BTreeSet;

use bevy::{ecs::system::SystemParam, math::DVec3, prelude::*};
use game_engine::body_key::BodyKey;
use game_engine::identity::StableEntityIndex;
use game_engine::residency::{
    BodyRef, GameTickSet, PinRequests, Residency, ResidencySet, ResidencyTable,
};
use game_engine::streaming::{GenState, GenTable};
use game_engine::voxel::{chunk_voxels_per_axis, ChunkKey, VoxVolume, VoxelSet};
#[cfg(feature = "physics")]
use game_engine::voxel::{
    Collider, ColliderDisabled, ColliderOf, RigidBody, RigidBodyDisabled, VoxelCollider,
    VoxelCollisionReadiness, VoxelSolidity,
};

use crate::gameplay::GameplaySet;
use crate::voxel::{PendingUnloads, StagedChunks};

use placement::{expire_actor_requests, spawn_ready_actors};
pub use placement::{ActorAdmissionConfig, ActorSpawnQueue, ActorSpawnRequest};

// Include the floor chunk even while the feet are resting just above a chunk boundary.
const CONTACT_MARGIN: f32 = 0.05;
const MAX_SWEEP_CHUNKS: i64 = 64;
const ACTOR_PIN_NAMESPACE: u32 = u32::from_be_bytes(*b"ACTR");
type ChunkPair = (BodyKey, ChunkKey);

/// World-axis-aligned bounds relative to an actor's position, in meters.
#[derive(Component, Clone, Copy, Debug)]
pub struct ActorFootprint {
    min: Vec3,
    max: Vec3,
}

impl ActorFootprint {
    /// Both corners must be finite and ordered. Invalid bounds fail closed.
    pub const fn new(min: Vec3, max: Vec3) -> Self {
        Self { min, max }
    }

    /// Read-only bounds; `None` unless both corners are finite and ordered.
    pub fn corners(self) -> Option<(Vec3, Vec3)> {
        (self.min.is_finite() && self.max.is_finite() && self.min.cmple(self.max).all())
            .then_some((self.min, self.max))
    }

    fn chunks(self, volume: &VoxVolume, from: Vec3, to: Vec3) -> Option<ChunkRange> {
        if !from.is_finite() || !to.is_finite() || !self.min.cmple(self.max).all() {
            return None;
        }
        let span = volume.voxel_size.to_num::<f64>() * f64::from(chunk_voxels_per_axis());
        let margin = Vec3::splat(CONTACT_MARGIN);
        let min = from.min(to).as_dvec3() + (self.min - margin).as_dvec3();
        let max = from.max(to).as_dvec3() + (self.max + margin).as_dvec3();
        ChunkRange::new(min, max, span, MAX_SWEEP_CHUNKS)
    }
}

/// Bounded, conservative coverage of a swept AABB. Never round a coordinate to a voxel.
#[derive(Clone, Copy)]
struct ChunkRange {
    min: IVec3,
    max: IVec3,
}

impl ChunkRange {
    fn new(min: DVec3, max: DVec3, span: f64, budget: i64) -> Option<Self> {
        let min = grid_floor(min, span)?;
        let max = grid_floor(max, span)?;
        let extent = max.as_i64vec3() - min.as_i64vec3() + 1;
        let count = extent.x.checked_mul(extent.y)?.checked_mul(extent.z)?;
        (min.cmple(max).all() && count <= budget).then_some(Self { min, max })
    }

    fn keys(self) -> impl Iterator<Item = ChunkKey> {
        (self.min.x..=self.max.x).flat_map(move |x| {
            (self.min.y..=self.max.y)
                .flat_map(move |y| (self.min.z..=self.max.z).map(move |z| ChunkKey::new(x, y, z)))
        })
    }
}

pub(super) fn grid_floor(position: DVec3, span: f64) -> Option<IVec3> {
    let key = (position / span).floor();
    // Leave room for chunk neighbors and i32 chunk-to-voxel arithmetic in the generator.
    let limit = f64::from(i32::MAX / chunk_voxels_per_axis() - 2);
    (span.is_finite() && span > 0.0 && key.abs().cmple(DVec3::splat(limit)).all())
        .then(|| key.as_ivec3())
}

#[derive(SystemParam)]
struct ActorTerrain<'w, 's> {
    index: Option<Res<'w, StableEntityIndex>>,
    residency: Option<Res<'w, ResidencyTable>>,
    generation: Option<Res<'w, GenTable>>,
    unloading: Option<Res<'w, PendingUnloads>>,
    staged: Option<Res<'w, StagedChunks>>,
    volumes: Query<'w, 's, &'static VoxVolume>,
    #[cfg(feature = "physics")]
    physics: TerrainPhysics<'w, 's>,
}

#[cfg(feature = "physics")]
#[derive(SystemParam)]
struct TerrainPhysics<'w, 's> {
    readiness: Option<Res<'w, VoxelCollisionReadiness>>,
    solidity: Option<Res<'w, VoxelSolidity>>,
    bodies: Query<'w, 's, &'static RigidBody, (With<VoxelCollider>, Without<RigidBodyDisabled>)>,
    colliders: Query<'w, 's, &'static ColliderOf, (With<Collider>, Without<ColliderDisabled>)>,
}

impl ActorTerrain<'_, '_> {
    fn volume(&self, body: BodyKey) -> Option<(Entity, &VoxVolume)> {
        let root = self.index.as_ref()?.entity(body.stable_id())?;
        Some((root, self.volumes.get(root).ok()?))
    }

    fn data_ready(&self, body: BodyKey, key: ChunkKey) -> bool {
        let pair = (body, key);
        self.residency.as_ref().is_some_and(|table| {
            table.target(body, key) >= Residency::Data
                && table.reached(body, key) >= Residency::Data
        }) && self
            .generation
            .as_ref()
            .is_some_and(|gen| gen.gen_state(pair) == GenState::Determined)
            && self
                .unloading
                .as_ref()
                .is_some_and(|state| !state.0.contains_key(&pair))
            && self
                .staged
                .as_ref()
                .is_some_and(|state| !state.0.contains_key(&pair))
    }

    fn ready(&self, body: BodyKey, root: Entity, volume: &VoxVolume, range: ChunkRange) -> bool {
        range.keys().all(|key| {
            self.data_ready(body, key)
                && volume.contains_chunk(&key)
                && self.collision_ready(root, volume, key)
        })
    }

    #[cfg(not(feature = "physics"))]
    fn collision_ready(&self, _root: Entity, _volume: &VoxVolume, _key: ChunkKey) -> bool {
        true
    }

    #[cfg(feature = "physics")]
    fn collision_ready(&self, root: Entity, volume: &VoxVolume, key: ChunkKey) -> bool {
        matches!(self.physics.bodies.get(root), Ok(RigidBody::Static))
            && self
                .physics
                .readiness
                .as_ref()
                .zip(self.physics.solidity.as_ref())
                .and_then(|(readiness, solidity)| readiness.outcome(root, volume, key, solidity))
                .is_some_and(|collider| {
                    collider.is_none_or(|entity| {
                        self.physics
                            .colliders
                            .get(entity)
                            .is_ok_and(|parent| parent.body == root)
                    })
                })
    }
}

#[derive(Resource, Default)]
struct MotionProbes(BTreeSet<ChunkPair>);

/// Shared check for controllers: hold the old pose and request missing chunks on rejection.
/// The gate is inert in non-streaming worlds and for entities without an actor footprint.
#[derive(SystemParam)]
pub struct ActorMotionGate<'w, 's> {
    terrain: ActorTerrain<'w, 's>,
    probes: Option<ResMut<'w, MotionProbes>>,
}

impl ActorMotionGate<'_, '_> {
    /// Check the entire swept footprint before committing a translation.
    pub fn allows(
        &mut self,
        footprint: Option<&ActorFootprint>,
        body: Option<&BodyRef>,
        from: Vec3,
        to: Vec3,
    ) -> bool {
        let (Some(probes), Some(footprint)) = (self.probes.as_deref_mut(), footprint) else {
            return true;
        };
        let Some(&BodyRef(body)) = body else {
            return false;
        };
        let Some((root, volume)) = self.terrain.volume(body) else {
            return false;
        };
        let Some(range) = footprint.chunks(volume, from, to) else {
            return false;
        };
        if self.terrain.ready(body, root, volume, range) {
            return true;
        }
        probes.0.extend(range.keys().map(|key| (body, key)));
        false
    }
}

fn pin_actor_chunks(
    mut pins: ResMut<PinRequests>,
    mut probes: ResMut<MotionProbes>,
    spawns: Res<ActorSpawnQueue>,
    terrain: ActorTerrain,
    actors: Query<(&ActorFootprint, &BodyRef, &Transform)>,
    mut previous: Local<BTreeSet<ChunkPair>>,
) {
    let mut next = std::mem::take(&mut probes.0);
    for (footprint, &BodyRef(body), transform) in &actors {
        if let Some((_, volume)) = terrain.volume(body) {
            let pos = transform.translation;
            if let Some(range) = footprint.chunks(volume, pos, pos) {
                next.extend(range.keys().map(|key| (body, key)));
            }
        }
    }
    for request in spawns.requests() {
        if let Some((_, volume)) = terrain.volume(request.body) {
            if let Some(range) = request.chunks(volume) {
                next.extend(range.keys().map(|key| (request.body, key)));
            }
        }
    }
    for &(body, key) in previous.difference(&next) {
        pins.pin(ACTOR_PIN_NAMESPACE, 0, body, key, Residency::None);
    }
    for &(body, key) in next.difference(&previous) {
        pins.pin(ACTOR_PIN_NAMESPACE, 0, body, key, Residency::Data);
    }
    *previous = next;
}

/// Ordered phase in which pending actors are admitted. After terrain edits/collider sync.
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ActorAdmissionSet;

/// 直接构造旧插件入口：内部仍走世界二级模块计划，保持旧行为（含物理守卫）。
#[allow(dead_code)]
pub(super) struct ActorAdmissionPlugin;

impl Plugin for ActorAdmissionPlugin {
    fn build(&self, app: &mut App) {
        crate::world::install_actor_admission(app);
    }
}

struct ActorAdmissionCorePlugin;

impl Plugin for ActorAdmissionCorePlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<ActorSpawnQueue>()
            .init_resource::<ActorAdmissionConfig>()
            .init_resource::<MotionProbes>()
            .configure_sets(
                FixedUpdate,
                (
                    GameplaySet::Motion.in_set(GameTickSet::Gameplay),
                    VoxelSet::Apply.after(GameTickSet::WorldChunk),
                    ActorAdmissionSet
                        .after(VoxelSet::Collision)
                        .before(GameTickSet::Save),
                ),
            )
            .add_systems(
                FixedUpdate,
                pin_actor_chunks
                    .in_set(GameTickSet::Residency)
                    .before(ResidencySet::Collect),
            );
    }
}

pub(super) fn install_admission_core(app: &mut App) {
    if !app.is_plugin_added::<ActorAdmissionCorePlugin>() {
        app.add_plugins(ActorAdmissionCorePlugin);
    }
}

struct ActorAdmissionSpawnPlugin;

impl Plugin for ActorAdmissionSpawnPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(
            FixedUpdate,
            (
                expire_actor_requests
                    .in_set(GameTickSet::Residency)
                    .before(pin_actor_chunks),
                spawn_ready_actors.in_set(ActorAdmissionSet),
            ),
        );
    }
}

pub(super) fn install_admission_spawn(app: &mut App) {
    if !app.is_plugin_added::<ActorAdmissionSpawnPlugin>() {
        app.add_plugins(ActorAdmissionSpawnPlugin);
    }
}

#[cfg(feature = "physics")]
struct ActorAdmissionPhysicsPlugin;

#[cfg(feature = "physics")]
impl Plugin for ActorAdmissionPhysicsPlugin {
    fn build(&self, app: &mut App) {
        physics::install(app);
    }
}

#[cfg(feature = "physics")]
pub(super) fn install_admission_physics(app: &mut App) {
    if !app.is_plugin_added::<ActorAdmissionPhysicsPlugin>() {
        app.add_plugins(ActorAdmissionPhysicsPlugin);
    }
}

#[cfg(not(feature = "physics"))]
pub(super) fn install_admission_physics(_app: &mut App) {}

#[cfg(test)]
mod module_tests {
    use super::*;

    #[test]
    fn actor_admission_plan_installs_core_spawn_and_cfg_physics_plugins() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        crate::world::install_actor_admission(&mut app);

        assert!(app.is_plugin_added::<ActorAdmissionCorePlugin>());
        assert!(app.is_plugin_added::<ActorAdmissionSpawnPlugin>());
        assert!(app.world().contains_resource::<ActorSpawnQueue>());
        assert!(app.world().contains_resource::<ActorAdmissionConfig>());
        assert!(app.world().contains_resource::<MotionProbes>());
        #[cfg(feature = "physics")]
        assert!(app.is_plugin_added::<ActorAdmissionPhysicsPlugin>());
    }

    #[test]
    fn direct_actor_admission_plugin_uses_same_plan_and_dedupes() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(ActorAdmissionPlugin);
        crate::world::install_actor_admission(&mut app);

        assert!(app.is_plugin_added::<ActorAdmissionCorePlugin>());
        assert!(app.is_plugin_added::<ActorAdmissionSpawnPlugin>());
        assert!(app.world().contains_resource::<ActorSpawnQueue>());
        #[cfg(feature = "physics")]
        assert!(app.is_plugin_added::<ActorAdmissionPhysicsPlugin>());
    }

    #[test]
    fn readonly_and_replica_assembly_keep_facts_but_omit_spawn() {
        for setup in ["readonly_session", "simulation_readonly", "replica"] {
            let mut app = App::new();
            match setup {
                "readonly_session" => {
                    app.insert_resource(crate::input::ReadOnlySession);
                }
                "simulation_readonly" => {
                    app.insert_resource(crate::rules::SimulationRole::ReadOnly);
                }
                "replica" => {
                    app.insert_resource(crate::rules::SimulationRole::ClientReplica);
                }
                _ => unreachable!(),
            }
            app.add_plugins(MinimalPlugins);
            app.add_plugins(ActorAdmissionPlugin);

            assert!(app.is_plugin_added::<ActorAdmissionCorePlugin>());
            assert!(app.world().contains_resource::<ActorSpawnQueue>());
            assert!(app.world().contains_resource::<ActorAdmissionConfig>());
            assert!(app.world().contains_resource::<MotionProbes>());
            assert!(
                !app.is_plugin_added::<ActorAdmissionSpawnPlugin>(),
                "{setup} 实际装配不得安装生成模块"
            );
        }
    }
}
