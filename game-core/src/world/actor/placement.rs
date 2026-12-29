use std::collections::BTreeMap;

use bevy::prelude::*;
#[cfg(feature = "physics")]
use game_engine::voxel::{ChunkKey, VoxOpsRead, VoxelInterner, VoxelSolidity};
use game_engine::{
    admission::{AdmissionId, AdmissionState, AdmissionTable, AdmissionTicket},
    body_key::BodyKey,
    modules::ModuleRole,
    residency::BodyRef,
    voxel::VoxVolume,
};

use crate::input::ReadOnlySession;
use crate::rules::SimulationRole;
use crate::world::modules::{module_role, module_role_from_world};

#[cfg(feature = "physics")]
use super::grid_floor;
use super::{ActorFootprint, ActorTerrain, ChunkRange};

// Search a bounded band around the generated surface; saved edits, not the heightmap, decide.
#[cfg(feature = "physics")]
const GROUND_SEARCH_VOXELS: i32 = 32;
#[cfg(feature = "physics")]
const SPAWN_GAP_VOXELS: f32 = 0.025;

type SpawnActor = Box<dyn FnOnce(&mut World, Vec3) -> Option<Entity> + Send + Sync>;

/// Fixed-step policy for pending actor admission. The default leaves requests unbounded,
/// matching the historical admission contract; only an explicit configured timeout expires
/// pending requests.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActorAdmissionConfig {
    /// When set, a pending player request becomes `TimedOut` after this many `FixedUpdate`
    /// ticks. Zero expires on the next fixed step. `None` never expires.
    pub player_timeout_ticks: Option<u32>,
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ActorRequestKey {
    #[cfg(all(feature = "net", feature = "physics"))]
    Player(Entity),
    Ordinary(u64),
}

pub(crate) type ActorAdmissionTicket = AdmissionTicket<ActorRequestKey>;

struct PendingActor {
    request: ActorSpawnRequest,
    ticket: ActorAdmissionTicket,
}

/// Requests waiting for finalized resident data and matching physics.
///
/// Lifecycle state lives exclusively in [`AdmissionTable`]; this resource only owns the
/// host-side spawn callbacks and terrain/physics data needed to check readiness. Payloads are
/// keyed by monotonic [`AdmissionId`] so mixed ordinary/player commits preserve FIFO order.
#[derive(Resource, Default)]
pub struct ActorSpawnQueue {
    admission: AdmissionTable<ActorRequestKey>,
    requests: BTreeMap<AdmissionId, PendingActor>,
    next_ordinary: u64,
}

impl ActorSpawnQueue {
    /// Queue a spawn; the callback runs once, on admission, not when the request is added.
    pub fn push(&mut self, request: ActorSpawnRequest) {
        let key = ActorRequestKey::Ordinary(self.next_ordinary);
        self.next_ordinary = self
            .next_ordinary
            .checked_add(1)
            .expect("actor request id overflow");
        let ticket = self
            .admission
            .request(key, None)
            .expect("fresh ordinary actor request key");
        self.requests
            .insert(ticket.id, PendingActor { request, ticket });
    }

    #[cfg(all(feature = "net", feature = "physics"))]
    pub(crate) fn begin_player(
        &mut self,
        client: Entity,
        timeout_ticks: Option<u32>,
    ) -> Option<ActorAdmissionTicket> {
        self.admission
            .request(ActorRequestKey::Player(client), timeout_ticks)
            .ok()
    }

    #[cfg(all(feature = "net", feature = "physics"))]
    pub(crate) fn attach(&mut self, ticket: ActorAdmissionTicket, request: ActorSpawnRequest) {
        if self.admission.state(&ticket) != Some(AdmissionState::Pending) {
            return;
        }
        self.requests
            .insert(ticket.id, PendingActor { request, ticket });
    }

    #[cfg(all(feature = "net", feature = "physics"))]
    pub(crate) fn cancel_player(&mut self, client: Entity) -> bool {
        let key = ActorRequestKey::Player(client);
        let Some(ticket) = self.admission.active_ticket(&key) else {
            return false;
        };
        if !self.admission.cancel(&ticket) {
            return false;
        }
        self.requests.remove(&ticket.id);
        self.cleanup_terminal(ticket);
        true
    }

    pub(super) fn expire_requests(&mut self) {
        for ticket in self.admission.tick() {
            self.requests.remove(&ticket.id);
            self.cleanup_terminal(ticket);
        }
    }

    pub(super) fn requests(&self) -> impl Iterator<Item = &ActorSpawnRequest> {
        self.requests.values().map(|pending| &pending.request)
    }

    #[cfg(all(test, feature = "physics"))]
    pub(crate) fn pending_len(&self) -> usize {
        self.requests.len()
    }

    fn cleanup_terminal(&mut self, ticket: ActorAdmissionTicket) {
        self.admission.remove(&ticket);
    }
}

fn authority_allowed(
    read_only: Option<&ReadOnlySession>,
    simulation: Option<&SimulationRole>,
) -> bool {
    module_role(read_only.is_some(), simulation.copied()) == ModuleRole::Authority
}

pub(super) fn expire_actor_requests(
    mut queue: ResMut<ActorSpawnQueue>,
    read_only: Option<Res<ReadOnlySession>>,
    role: Option<Res<SimulationRole>>,
) {
    if !authority_allowed(read_only.as_deref(), role.as_deref()) {
        return;
    }
    queue.expire_requests();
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
    read_only: Option<Res<ReadOnlySession>>,
    role: Option<Res<SimulationRole>>,
    #[cfg(feature = "physics")] interner: Res<VoxelInterner>,
) {
    if !authority_allowed(read_only.as_deref(), role.as_deref()) {
        return;
    }
    if queue.requests.is_empty() {
        return;
    }
    let ids: Vec<AdmissionId> = queue.requests.keys().copied().collect();
    for id in ids {
        let Some(pending) = queue.requests.get(&id) else {
            continue;
        };
        let ticket = pending.ticket;
        if pending
            .request
            .lifetime
            .is_some_and(|entity| !lifetimes.contains(entity))
        {
            let _ = queue.admission.cancel(&ticket);
            queue.requests.remove(&id);
            queue.cleanup_terminal(ticket);
            continue;
        }
        let Some(position) = admitted_position(
            &pending.request,
            &terrain,
            #[cfg(feature = "physics")]
            &interner,
        ) else {
            continue;
        };
        commands.queue(move |world: &mut World| {
            // 延迟提交可能晚于排队后的角色切换：提交时必须重新确认权威角色，
            // 只读/副本直接返回，不生成、不清理也不消耗排队请求。
            if module_role_from_world(world) != ModuleRole::Authority {
                return;
            }
            // 新版宿主在排队后同一步发生故障时同样禁止延迟生成；旧宿主没有
            // `SimulationState`，保持原有准入提交行为。
            if world
                .get_resource::<game_engine::simulation::SimulationState>()
                .is_some_and(|state| state.fault().is_some())
            {
                return;
            }
            let pending = {
                let mut queue = world.resource_mut::<ActorSpawnQueue>();
                if queue.admission.state(&ticket) != Some(AdmissionState::Pending) {
                    return;
                }
                let Some(pending) = queue.requests.remove(&id) else {
                    return;
                };
                if pending.ticket != ticket {
                    queue.requests.insert(id, pending);
                    return;
                }
                pending
            };
            let PendingActor { request, ticket } = pending;
            let ActorSpawnRequest {
                body,
                footprint,
                spawn,
                lifetime,
                ..
            } = request;
            if lifetime.is_some_and(|entity| world.get_entity(entity).is_err()) {
                let mut queue = world.resource_mut::<ActorSpawnQueue>();
                let _ = queue.admission.reject(&ticket);
                queue.cleanup_terminal(ticket);
                return;
            }
            if !world
                .resource_mut::<ActorSpawnQueue>()
                .admission
                .mark_ready(&ticket)
            {
                let mut queue = world.resource_mut::<ActorSpawnQueue>();
                queue.cleanup_terminal(ticket);
                return;
            }
            let Some(actor) = spawn(world, position) else {
                let mut queue = world.resource_mut::<ActorSpawnQueue>();
                let _ = queue.admission.reject(&ticket);
                queue.cleanup_terminal(ticket);
                return;
            };
            let admitted = {
                let mut queue = world.resource_mut::<ActorSpawnQueue>();
                let admitted = queue.admission.admit(&ticket);
                queue.cleanup_terminal(ticket);
                admitted
            };
            if !admitted {
                world.despawn(actor);
                return;
            }
            let mut actor = world.entity_mut(actor);
            actor.insert((footprint, BodyRef(body)));
            if let Some(mut transform) = actor.get_mut::<Transform>() {
                transform.translation = position;
            } else {
                actor.insert(Transform::from_translation(position));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(all(feature = "net", feature = "physics"))]
    use game_engine::identity::StableEntityId;

    #[cfg(all(feature = "net", feature = "physics"))]
    fn request() -> ActorSpawnRequest {
        ActorSpawnRequest::try_new(
            BodyKey::new(StableEntityId(1)),
            ActorFootprint::new(Vec3::splat(-0.2), Vec3::splat(0.2)),
            Vec3::ZERO,
            |_, _| None,
        )
    }

    #[test]
    fn default_admission_config_keeps_requests_unbounded() {
        assert_eq!(ActorAdmissionConfig::default().player_timeout_ticks, None);
    }

    #[cfg(all(feature = "net", feature = "physics"))]
    #[test]
    fn ordinary_player_and_ordinary_commit_in_admission_id_order() {
        let mut world = World::new();
        let client = world.spawn_empty().id();
        let mut queue = ActorSpawnQueue::default();
        queue.push(request());
        let player = queue.begin_player(client, None).unwrap();
        queue.attach(player, request());
        queue.push(request());
        let order: Vec<_> = queue
            .requests
            .values()
            .map(|pending| pending.ticket.key)
            .collect();
        assert_eq!(
            order,
            vec![
                ActorRequestKey::Ordinary(0),
                ActorRequestKey::Player(client),
                ActorRequestKey::Ordinary(1),
            ]
        );
    }

    #[cfg(all(feature = "net", feature = "physics"))]
    #[test]
    fn reconnect_same_entity_increments_generation_and_rejects_stale_ticket() {
        let mut world = World::new();
        let client = world.spawn_empty().id();
        let mut queue = ActorSpawnQueue::default();
        let first = queue.begin_player(client, None).unwrap();
        queue.attach(first, request());
        assert!(queue.cancel_player(client));
        assert!(queue.requests.is_empty());
        assert!(queue.admission.is_empty());
        assert_eq!(queue.admission.state(&first), None);
        let second = queue.begin_player(client, None).unwrap();
        assert_ne!(first.id, second.id);
        assert!(second.generation > first.generation);
        assert_eq!(queue.admission.state(&first), None);
        assert!(!queue.admission.mark_ready(&first));
        assert!(!queue.admission.admit(&first));
        assert!(!queue.admission.reject(&first));
        assert!(!queue.admission.cancel(&first));
        assert!(!queue.admission.remove(&first));
        assert_eq!(
            queue.admission.state(&second),
            Some(AdmissionState::Pending)
        );
        queue.attach(second, request());
        assert_eq!(queue.requests.len(), 1);
    }

    #[cfg(all(feature = "net", feature = "physics"))]
    #[test]
    fn stale_attach_after_cancel_is_ignored_and_readmission_is_clean() {
        let mut world = World::new();
        let client = world.spawn_empty().id();
        let mut queue = ActorSpawnQueue::default();
        let first = queue.begin_player(client, None).unwrap();
        assert!(queue.cancel_player(client));
        queue.attach(first, request());
        assert!(queue.requests.is_empty());
        assert!(queue.admission.is_empty());
        let second = queue.begin_player(client, None).unwrap();
        assert!(second.generation > first.generation);
        queue.attach(second, request());
        assert_eq!(queue.requests.len(), 1);
        assert_eq!(
            queue.admission.state(&second),
            Some(AdmissionState::Pending)
        );
    }

    #[cfg(all(feature = "net", feature = "physics"))]
    #[test]
    fn cancelling_many_players_removes_every_terminal_slot() {
        let mut world = World::new();
        let mut queue = ActorSpawnQueue::default();
        let mut last_generation = None;
        for _ in 0..256 {
            let client = world.spawn_empty().id();
            let ticket = queue.begin_player(client, None).unwrap();
            if let Some(previous) = last_generation {
                assert!(ticket.generation > previous);
            }
            last_generation = Some(ticket.generation);
            queue.attach(ticket, request());
            assert!(queue.cancel_player(client));
            assert!(queue.requests.is_empty());
            assert!(queue.admission.is_empty());
        }
        assert_eq!(queue.admission.len(), 0);
    }

    #[cfg(all(feature = "net", feature = "physics"))]
    #[test]
    fn unbounded_player_request_survives_ticks_until_explicit_timeout() {
        let mut world = World::new();
        let client = world.spawn_empty().id();
        let mut queue = ActorSpawnQueue::default();
        let ticket = queue.begin_player(client, None).unwrap();
        queue.attach(ticket, request());
        for _ in 0..1000 {
            queue.expire_requests();
        }
        assert_eq!(
            queue.admission.state(&ticket),
            Some(AdmissionState::Pending)
        );
        assert_eq!(queue.requests.len(), 1);
    }
}
