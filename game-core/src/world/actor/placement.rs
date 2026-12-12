use bevy::prelude::*;
#[cfg(feature = "physics")]
use game_engine::voxel::{ChunkKey, VoxOpsRead, VoxelInterner, VoxelSolidity};
use game_engine::{body_key::BodyKey, residency::BodyRef, voxel::VoxVolume};

#[cfg(feature = "physics")]
use super::grid_floor;
use super::{ActorFootprint, ActorTerrain, ChunkRange};

// Search a bounded band around the generated surface; saved edits, not the heightmap, decide.
#[cfg(feature = "physics")]
const GROUND_SEARCH_VOXELS: i32 = 32;
#[cfg(feature = "physics")]
const SPAWN_GAP_VOXELS: f32 = 0.025;

type SpawnActor = Box<dyn FnOnce(&mut World, Vec3) -> Option<Entity> + Send + Sync>;

/// A spawn intent, not an actor. It requests data without registering a player, AI or rigid body.
pub struct ActorSpawnRequest {
    pub(super) body: BodyKey,
    footprint: ActorFootprint,
    position: Vec3,
    spawn: SpawnActor,
    lifetime: Option<Entity>,
    #[cfg(feature = "physics")]
    grounded: bool,
}

impl ActorSpawnRequest {
    /// Request an exact position on the given terrain. The callback creates a fresh top-level actor.
    pub fn new(
        body: BodyKey,
        footprint: ActorFootprint,
        position: Vec3,
        spawn: impl FnOnce(&mut World, Vec3) -> Entity + Send + Sync + 'static,
    ) -> Self {
        Self::try_new(body, footprint, position, move |world, at| {
            Some(spawn(world, at))
        })
    }

    pub(crate) fn try_new(
        body: BodyKey,
        footprint: ActorFootprint,
        position: Vec3,
        spawn: impl FnOnce(&mut World, Vec3) -> Option<Entity> + Send + Sync + 'static,
    ) -> Self {
        Self {
            body,
            footprint,
            position,
            spawn: Box::new(spawn),
            lifetime: None,
            #[cfg(feature = "physics")]
            grounded: false,
        }
    }

    /// Treat the position as a surface estimate for a feet-origin actor; wait for live support
    /// and free space near the estimate. Never fall back to the estimated (unverified) ground.
    #[cfg(feature = "physics")]
    pub fn on_ground(mut self) -> Self {
        self.grounded = true;
        self
    }

    /// Drop the intent if its lifetime entity is despawned before admission.
    #[cfg(all(feature = "net", feature = "physics"))]
    pub(crate) fn while_alive(mut self, lifetime: Entity) -> Self {
        self.lifetime = Some(lifetime);
        self
    }

    pub(super) fn chunks(&self, volume: &VoxVolume) -> Option<ChunkRange> {
        #[cfg(feature = "physics")]
        if self.grounded {
            let voxel = volume.voxel_size.to_num::<f32>();
            let below = Vec3::Y * (GROUND_SEARCH_VOXELS + 2) as f32 * voxel;
            let above = Vec3::Y * (GROUND_SEARCH_VOXELS + 1) as f32 * voxel;
            return self
                .footprint
                .chunks(volume, self.position - below, self.position + above);
        }
        self.footprint.chunks(volume, self.position, self.position)
    }
}

/// Requests waiting for finalized resident data and matching physics.
#[derive(Resource, Default)]
pub struct ActorSpawnQueue(Vec<ActorSpawnRequest>);

impl ActorSpawnQueue {
    /// Queue a spawn; the callback runs once, on admission, not when the request is added.
    pub fn push(&mut self, request: ActorSpawnRequest) {
        self.0.push(request);
    }

    pub(super) fn requests(&self) -> impl Iterator<Item = &ActorSpawnRequest> {
        self.0.iter()
    }
}

#[cfg(feature = "physics")]
struct Ground<'a> {
    volume: &'a VoxVolume,
    interner: &'a VoxelInterner,
    solidity: &'a VoxelSolidity,
}

#[cfg(feature = "physics")]
impl Ground<'_> {
    fn free(&self, voxel: ChunkKey) -> Option<bool> {
        let axis = game_engine::voxel::chunk_voxels_per_axis();
        let cell = IVec3::new(voxel.x, voxel.y, voxel.z);
        let key = cell.div_euclid(IVec3::splat(axis));
        let tree = self.volume.get_chunk(&ChunkKey::new(key.x, key.y, key.z))?;
        let block = tree
            .get(self.interner.inner(), cell.rem_euclid(IVec3::splat(axis)))
            .unwrap_or_default();
        Some(!self.solidity.is_solid(block))
    }

    fn stand_near(
        &self,
        estimate: Vec3,
        footprint: ActorFootprint,
        ready: impl Fn(Vec3) -> bool,
    ) -> Option<Vec3> {
        let size = self.volume.voxel_size.to_num::<f64>();
        let center = grid_floor(estimate.as_dvec3(), size)?;
        let nominal_top = (f64::from(estimate.y) / size).round() as i32;
        let offsets = std::iter::once(0).chain((1..=GROUND_SEARCH_VOXELS).flat_map(|i| [i, -i]));
        for offset in offsets {
            let top = nominal_top + offset;
            if self.free(ChunkKey::new(center.x, top - 1, center.z)) != Some(false) {
                continue;
            }
            let y = (f64::from(top) * size + (f64::from(SPAWN_GAP_VOXELS) * size).min(0.02)) as f32;
            let feet = Vec3::new(estimate.x, y, estimate.z);
            if !ready(feet) {
                continue;
            }
            let feet64 = feet.as_dvec3();
            let clearance = ChunkRange::new(
                feet64 + footprint.min.as_dvec3(),
                feet64 + footprint.max.as_dvec3(),
                size,
                1024,
            )?;
            if clearance.keys().all(|cell| self.free(cell) == Some(true)) {
                return Some(feet);
            }
        }
        None
    }
}

fn admitted_position(
    request: &ActorSpawnRequest,
    terrain: &ActorTerrain,
    #[cfg(feature = "physics")] interner: &VoxelInterner,
) -> Option<Vec3> {
    let (root, volume) = terrain.volume(request.body)?;
    let ready = |position| {
        request
            .footprint
            .chunks(volume, position, position)
            .is_some_and(|range| terrain.ready(request.body, root, volume, range))
    };
    #[cfg(feature = "physics")]
    if request.grounded {
        request.chunks(volume)?;
        return Ground {
            volume,
            interner,
            solidity: terrain.physics.solidity.as_deref()?,
        }
        .stand_near(request.position, request.footprint, ready);
    }
    ready(request.position).then_some(request.position)
}

pub(super) fn spawn_ready_actors(
    mut commands: Commands,
    mut queue: ResMut<ActorSpawnQueue>,
    terrain: ActorTerrain,
    lifetimes: Query<()>,
    #[cfg(feature = "physics")] interner: Res<VoxelInterner>,
) {
    if queue.0.is_empty() {
        return;
    }
    for request in std::mem::take(&mut queue.0) {
        if request.lifetime.is_some_and(|e| !lifetimes.contains(e)) {
            continue;
        }
        let Some(position) = admitted_position(
            &request,
            &terrain,
            #[cfg(feature = "physics")]
            &interner,
        ) else {
            queue.0.push(request);
            continue;
        };
        commands.queue(move |world: &mut World| {
            if request
                .lifetime
                .is_some_and(|e| world.get_entity(e).is_err())
            {
                return;
            }
            let Some(actor) = (request.spawn)(world, position) else {
                return;
            };
            let mut actor = world.entity_mut(actor);
            actor.insert((request.footprint, BodyRef(request.body)));
            if let Some(mut transform) = actor.get_mut::<Transform>() {
                transform.translation = position;
            } else {
                actor.insert(Transform::from_translation(position));
            }
        });
    }
}
