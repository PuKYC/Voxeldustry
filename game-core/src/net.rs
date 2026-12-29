//! Transport-independent Replicon protocol. Install Replicon and the normal core
//! simulation first, then exactly one role plugin. Only Replicated entities opt in.
mod compiled;
mod compiled_motion;
#[cfg(feature = "physics")]
mod player;
mod session;
mod survival;
pub use compiled::{CompiledNetReplicaPlugin, CompiledNetServerPlugin, CompiledServerScope};
pub use compiled_motion::{CompiledMotionReplicaPlugin, CompiledMotionServerPlugin};
pub use survival::OwnerHunger;
#[cfg(test)]
mod session_tests;
#[cfg(feature = "physics")]
pub use player::queue_streamed_player;
pub use session::RuleRoom;

use crate::{
    gameplay::GameplaySet,
    input::ActorInputCaps,
    prediction::{move_controlled_player, HISTORY_CAPACITY},
    privacy::*,
    rules::SimulationRole,
    static_data::prototype::{Prototype, PrototypeId},
    world::actor::ActorSpawnQueue,
};
pub use crate::{
    gameplay::{Facing, Velocity},
    prediction::{NetPredictionPlugin, Snapshot, ACCEL, MAX_SPEED},
};
use bevy::{ecs::entity::EntityHashMap, prelude::*};
use bevy_replicon::prelude::*;
use game_engine::net::AoiReplicationBridgePlugin;
use game_engine::{
    actor::{ActorInstance, ActorRuntime},
    input::{
        tick_delta, ControlsEntity, InputBuffer, InputSet, InputSource, LocalPlayer, SimulationTick,
    },
    presentation::{PresentedTransform, RenderTransform},
    rollback::RenderHistory,
};
pub use game_engine::{
    identity::StableEntityId,
    input::{ControlledBy, InputSourceId, PlayerInput},
    net::NetworkPlayer,
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// Which part of the acknowledged motion can be replayed by an owning client.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AvatarMotion {
    /// Legacy terrain-free controller; both position and yaw can be replayed.
    Planar,
    /// The server commits position and velocity; the owner predicts only its look.
    ServerOnly,
}

/// One committed pose and the client's input watermark at that boundary.
#[derive(Component, Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuthoritativeSnapshot {
    pub tick: u32,
    /// Last consumed input when this pose was sampled, not a live watermark.
    pub input_tick: Option<u32>,
    pub motion: AvatarMotion,
    pub state: Snapshot,
}

/// A later consumed input that left the sampled pose unchanged. Never apply to another pose.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerInputAck {
    pub pose_tick: u32,
    pub input_tick: u32,
}

// Server-only. Install alongside owner data; no connection/entity ID is sent on the wire.
#[derive(Component)]
#[component(immutable)]
struct AckRecipient(Entity);

impl VisibilityFilter for AckRecipient {
    type ClientComponent = AuthorizedClient;
    type Scope = SingleComponent<OwnerInputAck>;

    fn is_visible(&self, client: Entity, authorized: Option<&AuthorizedClient>) -> bool {
        authorized.is_some() && self.0 == client
    }
}

/// No target/source IDs on the wire. Replicon authenticates the sender connection.
#[derive(Message, Clone, Copy, Debug, Serialize, Deserialize)]
pub struct ClientInput {
    pub tick: u32,
    pub input: PlayerInput,
}

/// Assigned by the login/session layer; never used to authorize a server input.
#[derive(Resource, Clone, Copy, Debug)]
pub struct LocalNetworkPlayer {
    pub id: StableEntityId,
    pub source: InputSourceId,
}
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BindLocalPlayerSet;

impl From<Prototype> for PrototypeId {
    fn from(p: Prototype) -> Self {
        p.0
    }
}
impl From<PrototypeId> for Prototype {
    fn from(p: PrototypeId) -> Self {
        Self(p)
    }
}

pub struct CoreNetSharedPlugin;
impl Plugin for CoreNetSharedPlugin {
    fn build(&self, app: &mut App) {
        // Prediction/replay integrates one dt per input. Bind the exact duration
        // (not rounded Hz) to Replicon's normal connection compatibility check.
        let step = app.world().resource::<Time<Fixed>>().timestep();
        app.world_mut()
            .resource_mut::<ProtocolHasher>()
            .add_custom(("core-motion-step-v2", step.as_secs(), step.subsec_nanos()));
        session::bind_definition(app);
        let lock_step = move |mut fixed: ResMut<Time<Fixed>>| {
            if fixed.timestep() != step {
                warn!("Restoring network fixed timestep to negotiated {step:?}");
                fixed.set_timestep(step);
            }
        };
        app.add_systems(First, lock_step)
            .add_systems(PreUpdate, lock_step)
            .add_systems(FixedPreUpdate, lock_step.before(InputSet::Availability))
            // RepliconPlugins may install both transports even in a replica.
            // Only the authority installs the component privacy filters.
            .configure_sets(
                PostUpdate,
                (
                    ServerSystems::IncrementTick.run_if(session::can_publish),
                    ServerSystems::Send.run_if(session::can_publish),
                    ServerSystems::SendPackets.run_if(session::can_publish),
                ),
            );
        app.replicate::<StableEntityId>()
            .replicate::<AuthoritativeSnapshot>()
            .replicate::<OwnerInputAck>()
            .replicate::<OwnerHunger>()
            .replicate_as::<Prototype, PrototypeId>()
            .replicate::<crate::presentation::payload::PresentationState>()
            .replicate::<crate::presentation::payload::InteractionHint>()
            .replicate::<ExactHealth>()
            .replicate::<InventoryContents>()
            .replicate::<StealthDetail>()
            .add_client_message::<ClientInput>(Channel::Ordered);
    }
}

pub struct CoreNetServerAoiPlugin;
impl Plugin for CoreNetServerAoiPlugin {
    fn build(&self, app: &mut App) {
        register_component_visibility(app);
        app.add_plugins(AoiReplicationBridgePlugin)
            .add_visibility_filter::<MissingPrivacyPolicy>()
            .add_systems(
                PostUpdate,
                guard_private_components.before(ServerSystems::Send),
            );
    }
}

// Replicon treats absent filters as public. A missing or removed policy must
// withhold private components even in release builds, without hiding the pose.
#[derive(Component)]
#[component(immutable)]
struct MissingPrivacyPolicy;

impl VisibilityFilter for MissingPrivacyPolicy {
    type ClientComponent = AuthorizedClient;
    type Scope = CorePrivacyScope;

    fn is_visible(&self, _: Entity, _: Option<&AuthorizedClient>) -> bool {
        false
    }
}

type PrivateData = Or<(
    With<ExactHealth>,
    With<InventoryContents>,
    With<StealthDetail>,
)>;

fn guard_private_components(
    mut commands: Commands,
    missing: Query<
        Entity,
        (
            With<Replicated>,
            PrivateData,
            Without<CoreRequiredPerception>,
            Without<MissingPrivacyPolicy>,
        ),
    >,
    restored: Query<Entity, (With<MissingPrivacyPolicy>, With<CoreRequiredPerception>)>,
) {
    for entity in &missing {
        commands.entity(entity).insert(MissingPrivacyPolicy);
    }
    for entity in &restored {
        commands.entity(entity).remove::<MissingPrivacyPolicy>();
    }
}

/// Network authority; install the core world profile before this role.
pub struct CoreNetServerPlugin;
impl Plugin for CoreNetServerPlugin {
    fn build(&self, app: &mut App) {
        session::lock_role(app, SimulationRole::ServerAuthority);
        app.add_plugins((CoreNetSharedPlugin, CoreNetServerAoiPlugin))
            .add_visibility_filter::<AckRecipient>()
            .add_visibility_filter::<survival::Recipient>()
            .add_systems(
                PostUpdate,
                survival::project
                    .before(ServerSystems::Send)
                    .run_if(session::can_publish),
            )
            .init_resource::<Incoming>()
            .init_resource::<ServerInputStats>()
            .add_systems(PreUpdate, receive_inputs.after(ServerSystems::Receive))
            .add_systems(
                FixedPreUpdate,
                consume_inputs
                    .after(InputSet::Availability)
                    .before(InputSet::Apply)
                    .run_if(crate::simulation_rules::gate::healthy),
            )
            .add_systems(
                FixedUpdate,
                move_controlled_player::<With<NetworkPlayer>>
                    .in_set(GameplaySet::Motion)
                    .run_if(not(resource_exists::<ActorSpawnQueue>)),
            );
        #[cfg(feature = "physics")]
        if app.world().contains_resource::<ActorSpawnQueue>() {
            player::install(app);
        }
        let capture = capture;
        #[cfg(feature = "physics")]
        let capture = capture.after(crate::gameplay::physics_player::PhysicsPlayerOutput);
        app.add_systems(FixedPostUpdate, capture.run_if(session::can_publish));
    }
}

#[derive(Default)]
struct Inbox {
    avatar: Option<Entity>,
    last: Option<u32>,
    ack: Option<u32>,
    queue: VecDeque<ClientInput>,
    continuous: PlayerInput,
    hold_left: u8,
    lead_balance: u32,
    budget_used: u16,
}
#[derive(Resource, Default)]
struct Incoming(EntityHashMap<Inbox>);
const QUEUE_LIMIT: usize = 32;
/// Initial forward lead available after the first legal packet. Client and
/// server ticks are not assumed to share an origin or phase.
const INPUT_INITIAL_LEAD: u32 = 512;
/// Forward lead replenished by each actual fixed step.
const INPUT_LEAD_PER_STEP: u32 = 1;
/// Maximum accumulated lead balance, bounding any single jump as well.
const INPUT_MAX_LEAD: u32 = 65_536;
/// Maximum input messages processed for one authorized connection per fixed step.
const INPUT_RECEIVE_BUDGET: u16 = 64;
/// Maximum missing fixed ticks bridged after an actual input sample.
pub const INPUT_HOLD_TICKS: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputRejection {
    Unauthorized,
    Stale,
    Window,
    Budget,
    Action,
}

#[derive(Resource, Default, Debug)]
pub struct ServerInputStats {
    /// Accepted samples evicted before simulation consumed them.
    pub overflow_drops: u64,
    /// Avatar-ticks on which non-neutral continuous input was reused.
    pub held_ticks: u64,
    /// All rejected input messages, including unauthorized senders.
    pub rejected_inputs: u64,
    pub rejected_unauthorized: u64,
    pub rejected_stale: u64,
    pub rejected_window: u64,
    pub rejected_budget: u64,
    pub rejected_actions: u64,
}

impl ServerInputStats {
    fn reject(&mut self, reason: InputRejection) {
        self.rejected_inputs = self.rejected_inputs.saturating_add(1);
        let counter = match reason {
            InputRejection::Unauthorized => &mut self.rejected_unauthorized,
            InputRejection::Stale => &mut self.rejected_stale,
            InputRejection::Window => &mut self.rejected_window,
            InputRejection::Budget => &mut self.rejected_budget,
            InputRejection::Action => &mut self.rejected_actions,
        };
        *counter = counter.saturating_add(1);
    }
}
mod input_policy;

fn receive_inputs(
    mut msgs: MessageReader<FromClient<ClientInput>>,
    mut stats: ResMut<ServerInputStats>,
    owners: Query<(Entity, &NetworkPlayer)>,
    clients: Query<(), With<AuthorizedClient>>,
    actions: Option<Res<game_engine::input::ResolvedActions>>,
    mut incoming: ResMut<Incoming>,
    mut bound: Local<EntityHashMap<Option<Entity>>>,
) {
    // Reuse storage only: permissions and unique ownership must be rebuilt each frame.
    bound.clear();
    for (avatar, owner) in &owners {
        bound
            .entry(owner.client)
            .and_modify(|e| *e = None)
            .or_insert(Some(avatar));
    }
    incoming
        .0
        .retain(|c, q| clients.contains(*c) && bound.get(c) == Some(&q.avatar));
    let actions = input_policy::action_mask(actions.as_deref());
    for msg in msgs.read() {
        let Some(c) = msg.client_id.entity() else {
            stats.reject(InputRejection::Unauthorized);
            continue;
        };
        let Some(&Some(avatar)) = bound.get(&c) else {
            stats.reject(InputRejection::Unauthorized);
            continue;
        };
        if !clients.contains(c) {
            stats.reject(InputRejection::Unauthorized);
            continue;
        }
        let q = incoming.0.entry(c).or_default();
        q.avatar = Some(avatar);
        match q.receive(msg.message, actions) {
            Ok(true) => stats.overflow_drops = stats.overflow_drops.saturating_add(1),
            Ok(false) => {}
            Err(reason) => stats.reject(reason),
        }
    }
}
fn consume_inputs(
    mut incoming: ResMut<Incoming>,
    mut stats: ResMut<ServerInputStats>,
    clients: Query<(), With<AuthorizedClient>>,
    owners: Query<(Entity, &NetworkPlayer)>,
    mut players: Query<(Entity, &NetworkPlayer, &mut PlayerInput), With<ActorInstance>>,
) {
    // Ownership can change between PreUpdate and a fixed step (including catch-up steps).
    incoming.0.retain(|c, q| {
        clients.contains(*c)
            && q.avatar
                .is_some_and(|a| owners.get(a).is_ok_and(|(_, o)| o.client == *c))
    });
    for (avatar, owner) in &owners {
        if incoming
            .0
            .get(&owner.client)
            .is_some_and(|q| q.avatar != Some(avatar))
        {
            incoming.0.remove(&owner.client);
        }
    }
    for q in incoming.0.values_mut() {
        q.end_fixed_step();
    }
    for (avatar, owner, mut input) in &mut players {
        *input = PlayerInput::NONE;
        let Some(q) = incoming
            .0
            .get_mut(&owner.client)
            .filter(|q| q.avatar == Some(avatar))
        else {
            continue;
        };
        *input = q.sample(&mut stats);
    }
}
type Captured<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Transform,
        Option<&'static Velocity>,
        Option<&'static Facing>,
        Option<&'static NetworkPlayer>,
        Option<&'static AuthoritativeSnapshot>,
        Option<&'static AckRecipient>,
        Option<&'static OwnerInputAck>,
    ),
    With<Replicated>,
>;

fn capture(
    mut commands: Commands,
    tick: Res<SimulationTick>,
    incoming: Res<Incoming>,
    players: Captured,
    streaming: Option<Res<ActorSpawnQueue>>,
    #[cfg(feature = "physics")] capsules: Query<
        (),
        With<crate::gameplay::physics_player::PlayerCollider>,
    >,
) {
    for (entity, t, v, f, owner, previous, recipient, prior_ack) in &players {
        let server_only = streaming.is_some() && owner.is_some();
        #[cfg(feature = "physics")]
        let server_only = server_only || capsules.contains(entity);
        let next = AuthoritativeSnapshot {
            tick: tick.0,
            motion: if server_only {
                AvatarMotion::ServerOnly
            } else {
                AvatarMotion::Planar
            },
            input_tick: owner
                .and_then(|o| incoming.0.get(&o.client))
                .filter(|q| q.avatar == Some(entity))
                .and_then(|q| q.ack),
            state: Snapshot {
                translation: t.translation,
                velocity: v.map_or(Vec3::ZERO, |v| v.linear),
                yaw: f.map_or(0., |f| f.yaw),
            },
        };
        publish_capture(
            &mut commands.entity(entity),
            next,
            owner.map(|o| o.client),
            previous,
            recipient,
            prior_ack,
        );
    }
}

fn publish_capture(
    entity: &mut EntityCommands,
    next: AuthoritativeSnapshot,
    owner: Option<Entity>,
    previous: Option<&AuthoritativeSnapshot>,
    recipient: Option<&AckRecipient>,
    prior_ack: Option<&OwnerInputAck>,
) {
    // Handing off the avatar changes the input timeline even if the pose stays put.
    let handoff = owner != recipient.map(|r| r.0);
    if handoff {
        if let Some(owner) = owner {
            entity.insert(AckRecipient(owner));
        } else {
            entity.remove::<AckRecipient>();
        }
    }
    let Some(pose) =
        previous.filter(|p| !handoff && p.motion == next.motion && p.state == next.state)
    else {
        entity.insert(next);
        if prior_ack.is_some() {
            entity.remove::<OwnerInputAck>();
        }
        return;
    };
    if let Some(input_tick) = next.input_tick.filter(|ack| Some(*ack) != pose.input_tick) {
        let ack = OwnerInputAck {
            pose_tick: pose.tick,
            input_tick,
        };
        if prior_ack != Some(&ack) {
            entity.insert(ack);
        }
    }
}

pub struct CoreNetClientPlugin;
impl Plugin for CoreNetClientPlugin {
    fn build(&self, app: &mut App) {
        session::lock_role(app, SimulationRole::ClientReplica);
        app.add_plugins((
            CoreNetSharedPlugin,
            crate::prediction::NetPredictionPlugin,
            crate::presentation::remote::RemotePresentationPlugin,
        ))
        .add_systems(
            OnExit(ClientState::Connected),
            disconnect.before(ClientSystems::Reset),
        )
        .configure_sets(PreUpdate, BindLocalPlayerSet.after(ClientSystems::Receive))
        .add_systems(PreUpdate, bind_local.in_set(BindLocalPlayerSet))
        .add_systems(PreUpdate, attach_local_actor.after(BindLocalPlayerSet))
        .add_systems(
            FixedPreUpdate,
            send_input
                .after(InputSet::Apply)
                .run_if(crate::simulation_rules::gate::healthy)
                .run_if(in_state(ClientState::Connected)),
        );
    }
}
/// Replicon resets transport state but deliberately leaves remote entities to the game.
fn disconnect(
    mut commands: Commands,
    replicas: Query<Entity, (With<Remote>, Allow<bevy::ecs::entity_disabling::Disabled>)>,
    staging: Option<Res<game_engine::input::InputStaging>>,
) {
    for e in &replicas {
        commands.entity(e).try_despawn();
    }
    commands.remove_resource::<LocalNetworkPlayer>();
    if let Some(staging) = staging {
        staging.clear();
    }
}

/// Client-local marker derived only from an accepted authoritative motion mode.
#[derive(Component)]
pub(crate) struct ServerDrivenPlayer;

pub(crate) fn set_owner_motion(owner: &mut EntityCommands, motion: AvatarMotion) {
    match motion {
        AvatarMotion::ServerOnly => {
            owner.insert(ServerDrivenPlayer);
        }
        AvatarMotion::Planar => {
            owner.remove::<ServerDrivenPlayer>();
        }
    }
}

#[derive(Component)]
struct LocalBinding(InputSourceId);
type Bindable<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<&'static StableEntityId>,
        Option<&'static AuthoritativeSnapshot>,
        Option<&'static LocalBinding>,
    ),
    Or<(With<AuthoritativeSnapshot>, With<LocalBinding>)>,
>;

fn bind_local(
    mut commands: Commands,
    local: Option<Res<LocalNetworkPlayer>>,
    tick: Option<Res<SimulationTick>>,
    players: Bindable,
) {
    for (e, id, snapshot, binding) in &players {
        if let (Some(l), Some(snapshot)) = (local.as_ref().filter(|l| id == Some(&l.id)), snapshot)
        {
            if binding.is_some_and(|b| b.0 == l.source) {
                continue;
            }
            let valid_watermark = snapshot
                .input_tick
                .is_none_or(|ack| tick.as_ref().is_none_or(|now| tick_delta(now.0, ack) >= 0));
            if !snapshot.state.is_finite() || !valid_watermark {
                continue;
            }
            let s = snapshot.state;
            let pose = RenderTransform::from_translation(s.translation).with_yaw(s.yaw);
            let mut presented = PresentedTransform::default();
            presented.set_sampled(pose, pose);
            let mut owner = commands.entity(e);
            set_owner_motion(&mut owner, snapshot.motion);
            owner.insert(crate::prediction::MotionHistory::default());
            owner.insert((
                LocalBinding(l.source),
                LocalPlayer,
                ControlledBy { source: l.source },
                InputSource { id: l.source },
                ControlsEntity { target: l.id },
                presented,
                InputBuffer::default(),
                PlayerInput::default(),
                crate::actor::MoveDirection::default(),
                crate::actor::LookDelta::default(),
                ActorInputCaps::default(),
                Transform::from_translation(s.translation),
                Velocity { linear: s.velocity },
                Facing {
                    yaw: s.yaw,
                    pitch: 0.,
                },
                RenderHistory::<Snapshot>::predicted(HISTORY_CAPACITY),
            ));
        } else if binding.is_some() {
            commands.entity(e).remove::<(
                LocalBinding,
                ServerDrivenPlayer,
                LocalPlayer,
                ControlledBy,
                InputSource,
                ControlsEntity,
                InputBuffer,
                PlayerInput,
                crate::actor::MoveDirection,
                crate::actor::LookDelta,
                ActorInputCaps,
                RenderHistory<Snapshot>,
                Velocity,
                Facing,
            )>();
            commands
                .entity(e)
                .remove::<(ActorInstance, crate::prediction::MotionHistory)>();
            if snapshot.is_some() {
                // Let remote ingestion keep the displayed endpoints across this frame.
                commands
                    .entity(e)
                    .insert(crate::presentation::remote::OwnerHandoff);
            } else {
                commands
                    .entity(e)
                    .remove::<(Transform, PresentedTransform)>();
            }
        }
    }
}
/// 给刚绑定的本地实体挂上 Actor 实例（客户端不复制 Actor 组件）。
fn attach_local_actor(world: &mut World) {
    let Some(runtime) = world.get_resource::<ActorRuntime>() else {
        return;
    };
    let player = runtime.archetype_id("player").unwrap();
    let streamed = runtime.archetype_id("streamed_player").unwrap();
    let entities: Vec<Entity> = world
        .query_filtered::<Entity, (With<LocalBinding>, Without<ActorInstance>)>()
        .iter(world)
        .collect();
    for entity in entities {
        let archetype = if world.get::<ServerDrivenPlayer>(entity).is_some() {
            streamed
        } else {
            player
        };
        crate::actor::attach_actor(world, entity, archetype).expect("attach local actor instance");
    }
}

fn send_input(
    tick: Res<SimulationTick>,
    players: Query<&PlayerInput, With<LocalBinding>>,
    mut msgs: MessageWriter<ClientInput>,
) {
    if let Ok(input) = players.single() {
        msgs.write(ClientInput {
            tick: tick.0,
            input: *input,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use game_engine::actor::{
        ActorInstance, ActorRuntime, PermissionSource, PermissionSourceParts, SourceToken,
    };
    use game_engine::math::FixedPoint;

    fn attach_player(app: &mut App, entity: Entity) {
        let archetype = app
            .world()
            .resource::<ActorRuntime>()
            .archetype_id("player")
            .unwrap();
        crate::actor::attach_actor(app.world_mut(), entity, archetype).unwrap();
    }

    fn set_blocked(app: &mut App, entity: Entity, blocked: &[&str]) {
        let mut parts = app
            .world()
            .get::<ActorInstance>(entity)
            .unwrap()
            .to_parts()
            .unwrap();
        let runtime = app.world().resource::<ActorRuntime>();
        let caps = blocked
            .iter()
            .filter_map(|name| runtime.capability_id(name))
            .collect();
        parts.permissions.sources = vec![PermissionSourceParts::new(
            SourceToken(1),
            PermissionSource {
                block_capabilities: caps,
                ..Default::default()
            },
        )];
        let instance = ActorInstance::from_parts(runtime, parts).unwrap();
        app.world_mut().entity_mut(entity).insert(instance);
    }

    #[test]
    fn bind_local_rejects_invalid_first_snapshot_and_recovers() {
        let mut app = App::new();
        let id = StableEntityId(7);
        app.insert_resource(SimulationTick(10))
            .insert_resource(LocalNetworkPlayer {
                id,
                source: InputSourceId(2),
            })
            .add_systems(PreUpdate, bind_local.in_set(BindLocalPlayerSet));
        let e = app
            .world_mut()
            .spawn((
                id,
                AuthoritativeSnapshot {
                    tick: 1,
                    input_tick: None,
                    motion: AvatarMotion::Planar,
                    state: Snapshot {
                        translation: Vec3::new(f32::NAN, 0.0, 0.0),
                        velocity: Vec3::Z,
                        yaw: 0.0,
                    },
                },
            ))
            .id();
        app.world_mut().run_schedule(PreUpdate);
        let entity = app.world().entity(e);
        assert!(entity.get::<LocalPlayer>().is_none());
        assert!(entity.get::<LocalBinding>().is_none());
        assert!(entity.get::<Transform>().is_none());
        assert!(entity.get::<Velocity>().is_none());
        assert!(entity.get::<Facing>().is_none());

        app.world_mut().entity_mut(e).insert(AuthoritativeSnapshot {
            tick: 2,
            input_tick: Some(11),
            motion: AvatarMotion::Planar,
            state: Snapshot {
                translation: Vec3::X,
                velocity: Vec3::X,
                yaw: 0.5,
            },
        });
        app.world_mut().run_schedule(PreUpdate);
        assert!(app.world().get::<LocalPlayer>(e).is_none());
        assert!(app.world().get::<Transform>(e).is_none());

        app.world_mut().entity_mut(e).insert(AuthoritativeSnapshot {
            tick: 3,
            input_tick: Some(10),
            motion: AvatarMotion::Planar,
            state: Snapshot {
                translation: 3. * Vec3::X,
                velocity: Vec3::Z,
                yaw: 0.25,
            },
        });
        app.world_mut().run_schedule(PreUpdate);
        let entity = app.world().entity(e);
        assert!(entity.get::<LocalPlayer>().is_some());
        assert_eq!(entity.get::<Transform>().unwrap().translation, 3. * Vec3::X);
        assert_eq!(entity.get::<Velocity>().unwrap().linear, Vec3::Z);
        assert_eq!(entity.get::<Facing>().unwrap().yaw, 0.25);
    }

    #[test]
    fn owner_to_remote_keeps_render_endpoints_and_stops_integrating() {
        use crate::presentation::remote::RemotePresentationPlugin;
        use game_engine::presentation::interp::advance_render_transforms;

        let mut app = App::new();
        let id = StableEntityId(3);
        app.init_resource::<Time<Fixed>>()
            .add_plugins((RemotePresentationPlugin, crate::gameplay::MovementPlugin))
            .add_systems(PreUpdate, bind_local.in_set(BindLocalPlayerSet))
            .add_systems(FixedPostUpdate, advance_render_transforms)
            .insert_resource(LocalNetworkPlayer {
                id,
                source: InputSourceId(1),
            });
        let snapshot = AuthoritativeSnapshot {
            tick: 100,
            input_tick: None,
            motion: AvatarMotion::Planar,
            state: Snapshot {
                translation: 5. * Vec3::X,
                velocity: Vec3::X,
                yaw: 0.5,
            },
        };
        let e = app.world_mut().spawn((id, snapshot)).id();
        app.world_mut().run_schedule(PreUpdate);
        assert!(app.world().get::<LocalPlayer>(e).is_some());
        let before = RenderTransform::from_translation(8. * Vec3::X).with_yaw(1.);
        let predicted = RenderTransform::from_translation(9. * Vec3::X).with_yaw(1.);
        app.world_mut()
            .get_mut::<PresentedTransform>(e)
            .unwrap()
            .set_sampled(before, predicted);
        app.world_mut().get_mut::<Transform>(e).unwrap().translation = 9. * Vec3::X;
        app.world_mut().remove_resource::<LocalNetworkPlayer>();
        app.world_mut().run_schedule(PreUpdate);
        // No fixed step yet: the renderer may still be between these endpoints.
        let p = app.world().get::<PresentedTransform>(e).unwrap();
        assert_eq!((p.prev, p.curr), (before, predicted));
        assert!(app.world().get::<Velocity>(e).is_none());
        assert!(app.world().get::<RenderHistory<Snapshot>>(e).is_none());
        assert!(app.world().get::<LocalPlayer>(e).is_none());
        let auth = RenderTransform::from_translation(snapshot.state.translation).with_yaw(0.5);
        for prev in [predicted, auth, auth] {
            app.world_mut().run_schedule(FixedUpdate);
            app.world_mut().run_schedule(FixedPostUpdate);
            let p = app.world().get::<PresentedTransform>(e).unwrap();
            assert_eq!((p.prev, p.curr), (prev, auth));
            assert_eq!(
                app.world().get::<Transform>(e).unwrap().translation,
                snapshot.state.translation
            );
        }
        app.world_mut()
            .entity_mut(e)
            .remove::<AuthoritativeSnapshot>();
        app.world_mut().run_schedule(PreUpdate);
        assert!(app.world().get::<Transform>(e).is_none());
        assert!(app.world().get::<PresentedTransform>(e).is_none());
    }

    #[test]
    fn protocol_hash_binds_fixed_step_and_clock_cannot_drift() {
        fn configured(hz: f64) -> App {
            let mut app = App::new();
            app.add_plugins((
                MinimalPlugins,
                bevy::state::app::StatesPlugin,
                RepliconPlugins,
            ));
            app.insert_resource(Time::<Fixed>::from_hz(hz));
            app.add_plugins(CoreNetSharedPlugin).finish();
            app.cleanup();
            app
        }
        let mut server = configured(60.0);
        let client = configured(60.0);
        let incompatible = configured(30.0);
        let hash = *server.world().resource::<ProtocolHash>();
        assert_eq!(hash, *client.world().resource::<ProtocolHash>());
        assert_ne!(hash, *incompatible.world().resource::<ProtocolHash>());
        server.insert_resource(Time::<Fixed>::from_hz(30.0));
        server.update();
        assert_eq!(
            server.world().resource::<Time<Fixed>>().timestep(),
            client.world().resource::<Time<Fixed>>().timestep()
        );
    }

    fn message(tick: u32) -> ClientInput {
        ClientInput {
            tick,
            input: PlayerInput::NONE,
        }
    }

    #[test]
    fn idle_ack_only_references_unchanged_pose_until_motion_resamples() {
        let mut app = App::new();
        app.init_resource::<Incoming>()
            .insert_resource(SimulationTick(1))
            .add_systems(Update, capture);
        let client = app.world_mut().spawn_empty().id();
        let e = app
            .world_mut()
            .spawn((Replicated, Transform::default(), NetworkPlayer { client }))
            .id();
        app.update();
        app.world_mut().resource_mut::<SimulationTick>().0 = 2;
        app.update();
        assert_eq!(app.world().get::<AuthoritativeSnapshot>(e).unwrap().tick, 1);
        app.world_mut().resource_mut::<Incoming>().0.insert(
            client,
            Inbox {
                avatar: Some(e),
                ack: Some(47),
                ..default()
            },
        );
        app.update();
        let snapshot = app.world().get::<AuthoritativeSnapshot>(e).unwrap();
        assert_eq!((snapshot.tick, snapshot.input_tick), (1, None));
        assert_eq!(
            app.world().get::<OwnerInputAck>(e),
            Some(&OwnerInputAck {
                pose_tick: 1,
                input_tick: 47
            })
        );
        app.world_mut().resource_mut::<SimulationTick>().0 = 3;
        app.world_mut().get_mut::<Transform>(e).unwrap().translation = Vec3::X;
        app.update();
        let snapshot = app.world().get::<AuthoritativeSnapshot>(e).unwrap();
        assert_eq!((snapshot.tick, snapshot.input_tick), (3, Some(47)));
        assert!(app.world().get::<OwnerInputAck>(e).is_none());
    }

    #[test]
    fn queue_wraps_rejects_replays_and_bounds_backlog() {
        let mut q = Inbox::default();
        for tick in [u32::MAX - 1, u32::MAX, 0, u32::MAX, 0, 1] {
            q.push(message(tick));
        }
        assert_eq!(
            q.queue.iter().map(|m| m.tick).collect::<Vec<_>>(),
            [u32::MAX - 1, u32::MAX, 0, 1]
        );
        for tick in 2..100 {
            q.push(message(tick));
        }
        assert_eq!(q.queue.len(), QUEUE_LIMIT);
        assert_eq!(q.queue.front().unwrap().tick, 100 - QUEUE_LIMIT as u32);
    }

    #[test]
    fn bounded_hold_never_repeats_edges_or_advances_ack() {
        let mut app = App::new();
        app.add_plugins(crate::actor::CoreActorPlugin)
            .init_resource::<Incoming>()
            .init_resource::<ServerInputStats>()
            .add_message::<FromClient<ClientInput>>()
            .add_systems(PreUpdate, receive_inputs)
            .add_systems(FixedPreUpdate, consume_inputs);
        let world = app.world_mut();
        let client = world.spawn(AuthorizedClient).id();
        let avatar = world
            .spawn((NetworkPlayer { client }, PlayerInput::default()))
            .id();
        attach_player(&mut app, avatar);
        let sprint = crate::input::actions::mask_of_name("sprint").unwrap();
        let jump = crate::input::actions::mask_of_name("jump").unwrap();
        let input = PlayerInput {
            move_x: FixedPoint::from_num(1),
            held: sprint | jump,
            pressed: jump,
            released: jump,
            look_yaw: FixedPoint::from_num(1),
            look_pitch: FixedPoint::from_num(-1),
            ..default()
        };
        {
            let world = app.world_mut();
            for tick in 0..=QUEUE_LIMIT as u32 {
                world.write_message(FromClient {
                    client_id: ClientId::Client(client),
                    message: ClientInput { tick, input },
                });
            }
            world.run_schedule(PreUpdate);
            assert_eq!(world.resource::<ServerInputStats>().overflow_drops, 1);
            assert_eq!(world.resource::<Incoming>().0[&client].ack, None);
            for tick in 1..=QUEUE_LIMIT as u32 {
                world.run_schedule(FixedPreUpdate);
                assert_eq!(*world.get::<PlayerInput>(avatar).unwrap(), input);
                assert_eq!(world.resource::<Incoming>().0[&client].ack, Some(tick));
            }
            // A replay does not extend the deadline. Actor permissions do not rewrite raw samples.
            world.write_message(FromClient {
                client_id: ClientId::Client(client),
                message: ClientInput {
                    tick: QUEUE_LIMIT as u32,
                    input,
                },
            });
            world.run_schedule(PreUpdate);
        }
        for n in 0..INPUT_HOLD_TICKS {
            if n == 1 {
                set_blocked(&mut app, avatar, &["walk", "jump"]);
            } else {
                set_blocked(&mut app, avatar, &[]);
            }
            let world = app.world_mut();
            world.run_schedule(FixedPreUpdate);
            assert_eq!(
                *world.get::<PlayerInput>(avatar).unwrap(),
                PlayerInput {
                    held: sprint,
                    move_x: input.move_x,
                    ..PlayerInput::NONE
                }
            );
            assert_eq!(
                world.resource::<Incoming>().0[&client].ack,
                Some(QUEUE_LIMIT as u32)
            );
        }
        {
            let world = app.world_mut();
            world.run_schedule(FixedPreUpdate);
            assert_eq!(
                *world.get::<PlayerInput>(avatar).unwrap(),
                PlayerInput::NONE
            );
            assert_eq!(
                world.resource::<ServerInputStats>().held_ticks,
                u64::from(INPUT_HOLD_TICKS)
            );

            world.write_message(FromClient {
                client_id: ClientId::Client(client),
                message: ClientInput {
                    tick: QUEUE_LIMIT as u32 + 1,
                    input,
                },
            });
            world.run_schedule(PreUpdate);
            world.entity_mut(client).remove::<AuthorizedClient>();
            world.run_schedule(FixedPreUpdate);
            assert_eq!(
                *world.get::<PlayerInput>(avatar).unwrap(),
                PlayerInput::NONE
            );
            assert!(world.resource::<Incoming>().0.is_empty());
        }
    }

    #[test]
    fn routed_input_requires_unique_authorized_owner_and_clamps_axes() {
        let mut app = App::new();
        app.add_plugins(crate::actor::CoreActorPlugin)
            .init_resource::<Incoming>()
            .init_resource::<ServerInputStats>()
            .add_message::<FromClient<ClientInput>>()
            .add_systems(Update, (receive_inputs, consume_inputs).chain());
        let client = app.world_mut().spawn(AuthorizedClient).id();
        let other = app.world_mut().spawn_empty().id();
        let target = app
            .world_mut()
            .spawn((NetworkPlayer { client }, PlayerInput::default()))
            .id();
        let denied = app
            .world_mut()
            .spawn((NetworkPlayer { client: other }, PlayerInput::default()))
            .id();
        attach_player(&mut app, target);
        attach_player(&mut app, denied);
        let input = PlayerInput {
            move_x: FixedPoint::from_num(42),
            move_y: FixedPoint::from_num(-1),
            ..Default::default()
        };
        for c in [other, client] {
            app.world_mut().write_message(FromClient {
                client_id: ClientId::Client(c),
                message: ClientInput { tick: 9, input },
            });
        }
        app.update();
        assert_eq!(
            *app.world().get::<PlayerInput>(target).unwrap(),
            PlayerInput {
                move_x: FixedPoint::from_num(1),
                move_y: FixedPoint::from_num(-1),
                ..Default::default()
            }
        );
        assert_eq!(
            *app.world().get::<PlayerInput>(denied).unwrap(),
            PlayerInput::NONE
        );
        assert_eq!(app.world().resource::<Incoming>().0[&client].ack, Some(9));
        app.world_mut().spawn(NetworkPlayer { client });
        app.world_mut().write_message(FromClient {
            client_id: ClientId::Client(client),
            message: ClientInput { tick: 10, input },
        });
        app.update();
        assert_eq!(
            *app.world().get::<PlayerInput>(target).unwrap(),
            PlayerInput::NONE
        );
        assert!(app.world().resource::<Incoming>().0.is_empty());
    }

    #[test]
    fn window_rejects_jumps_without_locking_normal_stream_and_allows_catchup() {
        let mut q = Inbox::default();
        q.push(message(10));
        q.push(message(10 + INPUT_INITIAL_LEAD + 1));
        assert_eq!(q.last, Some(10));
        assert_eq!(q.lead_balance, INPUT_INITIAL_LEAD);
        assert_eq!(q.queue.len(), 1);
        q.push(message(11));
        assert_eq!(q.last, Some(11));
        assert_eq!(q.lead_balance, INPUT_INITIAL_LEAD - 1);
        assert_eq!(q.queue.len(), 2);

        // A legitimate client that kept ticking through an outage catches up
        // once enough fixed steps elapsed, without syncing tick origins.
        let mut q = Inbox::default();
        q.push(message(1));
        for _ in 0..100 {
            q.end_fixed_step();
        }
        let catchup = 1 + 100 + INPUT_INITIAL_LEAD;
        q.push(message(catchup + 1));
        assert_eq!(q.last, Some(1));
        q.push(message(catchup));
        assert_eq!(q.last, Some(catchup));
        assert_eq!(q.lead_balance, 0);
        assert_eq!(q.queue.len(), 2);
        q.push(message(catchup + 1));
        assert_eq!(q.last, Some(catchup));
        assert_eq!(q.lead_balance, 0);
        assert_eq!(q.queue.len(), 2);

        // Tick wraparound preserves the same cumulative boundary.
        let origin = u32::MAX - 200;
        let mut q = Inbox::default();
        q.push(message(origin));
        q.push(message(origin.wrapping_add(300)));
        assert_eq!(q.last, Some(origin.wrapping_add(300)));
        q.push(message(origin.wrapping_add(INPUT_INITIAL_LEAD + 1)));
        assert_eq!(q.last, Some(origin.wrapping_add(300)));
        q.push(message(origin.wrapping_add(301)));
        assert_eq!(q.last, Some(origin.wrapping_add(301)));
        assert_eq!(q.queue.len(), 3);
    }

    #[test]
    fn consecutive_small_jumps_cannot_exceed_cumulative_lead_and_recover() {
        let mut q = Inbox::default();
        q.push(message(0));
        let hop = INPUT_INITIAL_LEAD / 2;
        for n in 1..=64u32 {
            q.push(message(n * hop));
        }
        // At step zero only 2 hops fit inside the cumulative lead boundary;
        // the remaining 62 small jumps are rejected without moving last.
        assert_eq!(q.last, Some(2 * hop));
        assert_eq!(q.lead_balance, 0);
        assert_eq!(q.queue.len(), 3);

        // Recovery needs an actual fixed step to replenish the boundary.
        q.push(message(2 * hop + 1));
        assert_eq!(q.last, Some(2 * hop));
        assert_eq!(q.lead_balance, 0);
        assert_eq!(q.queue.len(), 3);
        q.end_fixed_step();
        q.push(message(2 * hop + 1));
        assert_eq!(q.last, Some(2 * hop + 1));
        assert_eq!(q.lead_balance, 0);
        assert_eq!(q.queue.len(), 4);
    }

    #[test]
    fn lead_balance_refills_per_step_caps_and_never_overdraws() {
        let mut q = Inbox::default();
        q.push(message(0));
        assert_eq!(q.lead_balance, INPUT_INITIAL_LEAD);
        for _ in 0..(INPUT_MAX_LEAD as usize + 128) {
            q.end_fixed_step();
        }
        assert_eq!(q.lead_balance, INPUT_MAX_LEAD);

        // A single jump is bounded by the capped balance.
        q.push(message(INPUT_MAX_LEAD + 1));
        assert_eq!(q.last, Some(0));
        assert_eq!(q.lead_balance, INPUT_MAX_LEAD);
        q.push(message(INPUT_MAX_LEAD));
        assert_eq!(q.last, Some(INPUT_MAX_LEAD));
        assert_eq!(q.lead_balance, 0);

        // Empty balance cannot be overdrawn, and rejection is side-effect free.
        q.push(message(INPUT_MAX_LEAD + 1));
        assert_eq!(q.last, Some(INPUT_MAX_LEAD));
        assert_eq!(q.lead_balance, 0);
        q.end_fixed_step();
        assert_eq!(q.lead_balance, 1);
        q.push(message(INPUT_MAX_LEAD + 1));
        assert_eq!(q.last, Some(INPUT_MAX_LEAD + 1));
        assert_eq!(q.lead_balance, 0);
    }

    #[test]
    fn wrap_and_replay_boundaries_keep_balance_unchanged() {
        let mut q = Inbox::default();
        let start = u32::MAX - 2;
        q.push(message(start));
        q.push(message(u32::MAX));
        assert_eq!(q.lead_balance, INPUT_INITIAL_LEAD - 2);
        q.push(message(0));
        assert_eq!(q.lead_balance, INPUT_INITIAL_LEAD - 3);
        q.push(message(1));
        assert_eq!(q.last, Some(1));
        assert_eq!(q.lead_balance, INPUT_INITIAL_LEAD - 4);

        let before_last = q.last;
        let before_balance = q.lead_balance;
        let before_len = q.queue.len();
        for replay in [u32::MAX, 0, 1, start] {
            q.push(message(replay));
            assert_eq!(q.last, before_last);
            assert_eq!(q.lead_balance, before_balance);
            assert_eq!(q.queue.len(), before_len);
        }
        q.push(message(2));
        assert_eq!(q.last, Some(2));
        assert_eq!(q.lead_balance, before_balance - 1);
    }

    #[test]
    fn receive_budget_rejections_and_counters_are_bounded_per_fixed_step() {
        let mut app = App::new();
        app.add_plugins(crate::actor::CoreActorPlugin)
            .init_resource::<Incoming>()
            .init_resource::<ServerInputStats>()
            .add_message::<FromClient<ClientInput>>()
            .add_systems(PreUpdate, receive_inputs)
            .add_systems(FixedPreUpdate, consume_inputs);
        let world = app.world_mut();
        let client = world.spawn(AuthorizedClient).id();
        let other = world.spawn_empty().id();
        let avatar = world
            .spawn((NetworkPlayer { client }, PlayerInput::default()))
            .id();
        attach_player(&mut app, avatar);

        let accepted = u64::from(INPUT_RECEIVE_BUDGET);
        let input = PlayerInput::NONE;
        {
            let world = app.world_mut();
            for tick in 0..u32::try_from(accepted + 2).unwrap() {
                world.write_message(FromClient {
                    client_id: ClientId::Client(client),
                    message: ClientInput { tick, input },
                });
            }
            world.run_schedule(PreUpdate);
            let stats = world.resource::<ServerInputStats>();
            assert_eq!(stats.rejected_budget, 2);
            assert_eq!(stats.rejected_inputs, 2);
            assert_eq!(stats.overflow_drops, accepted - QUEUE_LIMIT as u64);
            let q = &world.resource::<Incoming>().0[&client];
            assert_eq!(q.last, Some(accepted as u32 - 1));
            assert_eq!(q.queue.len(), QUEUE_LIMIT);
            assert_eq!(
                q.queue.front().unwrap().tick,
                accepted as u32 - QUEUE_LIMIT as u32
            );

            // The next fixed step clears the receive budget and lets normal input in.
            world.run_schedule(FixedPreUpdate);
            world.write_message(FromClient {
                client_id: ClientId::Client(client),
                message: ClientInput {
                    tick: accepted as u32,
                    input,
                },
            });
            world.run_schedule(PreUpdate);
            let q = &world.resource::<Incoming>().0[&client];
            assert_eq!(q.last, Some(accepted as u32));
            assert_eq!(q.queue.len(), QUEUE_LIMIT);

            // Unauthorized, stale, out-of-window and bad-action messages are
            // rejected without moving the accepted watermark.
            let bad_action = ClientInput {
                tick: accepted as u32 + 1,
                input: PlayerInput {
                    held: 1u64 << 63,
                    ..PlayerInput::NONE
                },
            };
            world.write_message(FromClient {
                client_id: ClientId::Client(other),
                message: ClientInput {
                    tick: accepted as u32 + 1,
                    input,
                },
            });
            world.write_message(FromClient {
                client_id: ClientId::Client(client),
                message: ClientInput {
                    tick: accepted as u32,
                    input,
                },
            });
            world.write_message(FromClient {
                client_id: ClientId::Client(client),
                message: ClientInput {
                    tick: accepted as u32 + INPUT_INITIAL_LEAD + 2,
                    input,
                },
            });
            world.write_message(FromClient {
                client_id: ClientId::Client(client),
                message: bad_action,
            });
            world.run_schedule(PreUpdate);
            let stats = world.resource::<ServerInputStats>();
            assert_eq!(stats.rejected_unauthorized, 1);
            assert_eq!(stats.rejected_stale, 1);
            assert_eq!(stats.rejected_window, 1);
            assert_eq!(stats.rejected_actions, 1);
            assert_eq!(stats.rejected_inputs, 6);
            let q = &world.resource::<Incoming>().0[&client];
            assert_eq!(q.last, Some(accepted as u32));
            assert_eq!(q.queue.len(), QUEUE_LIMIT);
        }
    }
}
