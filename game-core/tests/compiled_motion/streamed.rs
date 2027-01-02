use super::*;
use game_core::{
    input::{raw::RawInputFrame, staging::InputStaging, CoreActions},
    net::{queue_streamed_player, AvatarMotion, LocalNetworkPlayer, OwnerInputAck, Snapshot},
    simulation_rules::CompiledSurvivalHost,
    static_data::voxel::{DEFAULT_VOXEL_SIZE, STONE_BLOCK},
    voxel::VoxelStreamConfig,
    world::{
        actor::{ActorAdmissionConfig, ActorFootprint},
        streaming::compiled::{create_with_plugins, CompiledStreamingConfig},
    },
};
use game_engine::{
    body_key::BodyKey,
    identity::StableEntityIndex,
    input::{InputSourceId, LocalPlayer, SimulationTick},
    residency::{BodyRef, ChunkReached, PinRequests, Residency, ResidencyTable},
    streaming::{voxel::GenState, KeyedStateTable},
    voxel::{
        chunk_voxels_per_axis, ChunkKey, LinearVelocity, MaxDepth, RigidBody, VoxOpsWrite, VoxTree,
        VoxVolume, VoxelInterner, CHUNK_DEPTH,
    },
};

const SOURCE: InputSourceId = InputSourceId(11);
const FIRST: ChunkKey = ChunkKey::new(0, 0, 0);
const NEXT: ChunkKey = ChunkKey::new(1, 0, 0);
const FLOOR_TOP: i32 = 6;

fn step(app: &mut App) {
    let mut time = app.world_mut().resource_mut::<Time<Fixed>>();
    let dt = time.timestep();
    time.accumulate_overstep(dt);
    app.update();
}

fn surface() -> f32 {
    FLOOR_TOP as f32 * DEFAULT_VOXEL_SIZE.to_num::<f32>()
}

fn chunk_span() -> f32 {
    chunk_voxels_per_axis() as f32 * DEFAULT_VOXEL_SIZE.to_num::<f32>()
}

struct Session {
    server: App,
    client: App,
    terrain: Entity,
    body: BodyKey,
    connection: Entity,
    _root: TempRoot,
}

impl Session {
    fn new() -> Self {
        Self::with_player_timeout(None)
    }

    fn with_player_timeout(player_timeout_ticks: Option<u32>) -> Self {
        let root = TempRoot::new("streamed");
        let mut server =
            create_with_plugins(root.path(), CompiledStreamingConfig::new(1, 1), |app| {
                app.add_plugins(StatesPlugin);
                app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
                app.insert_resource(VoxelStreamConfig {
                    max_resolve_per_tick: 0,
                    ..default()
                });
                if player_timeout_ticks.is_some() {
                    app.insert_resource(ActorAdmissionConfig {
                        player_timeout_ticks,
                    });
                }
                app.add_plugins(RepliconPlugins.set(ServerPlugin::new(PostUpdate)));
                let simulation = app
                    .world()
                    .get_resource::<CompiledSurvivalHost>()
                    .ok_or_else(|| "缺少 CompiledSurvivalHost".to_string())?
                    .simulation()
                    .clone();
                let dynamic = DynamicWorld::bind_compiled(app.world_mut(), &simulation)
                    .map_err(|error| error.to_string())?;
                app.add_plugins(CompiledNetServerPlugin::new(simulation, dynamic));
                app.add_plugins(CompiledMotionServerPlugin);
                Ok(())
            })
            .expect("真实编译流式房间应装配网络与运动插件");
        let compiled = server
            .world()
            .get_resource::<CompiledSurvivalHost>()
            .expect("编译流式宿主")
            .simulation()
            .clone();
        let mut client = client_fixture(&compiled);
        for app in [&mut server, &mut client] {
            app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
            app.update();
        }
        assert_eq!(
            server.world().resource::<ProtocolHash>(),
            client.world().resource::<ProtocolHash>(),
            "streamed and planar profiles must negotiate the same movement protocol"
        );
        let connection = connect(&mut server, &mut client);
        let (terrain, id) = {
            let world = server.world_mut();
            let mut query = world.query_filtered::<(Entity, &StableEntityId), With<VoxVolume>>();
            let (terrain, &id) = query.single(world).unwrap();
            (terrain, id)
        };
        let world = server.world();
        assert_eq!(
            world.resource::<StableEntityIndex>().entity(id),
            Some(terrain)
        );
        assert_eq!(world.get::<RigidBody>(terrain), Some(&RigidBody::Static));
        Self {
            server,
            client,
            terrain,
            body: BodyKey::new(id),
            connection,
            _root: root,
        }
    }

    fn queue(&mut self, x: f32) -> Option<StableEntityId> {
        queue_streamed_player(
            self.server.world_mut(),
            self.connection,
            SOURCE,
            self.body,
            Vec3::new(x, surface(), 6.0),
        )
    }

    fn resolve_floor(&mut self, key: ChunkKey) {
        let world = self.server.world_mut();
        let axis = chunk_voxels_per_axis();
        let mut tree = VoxTree::new(MaxDepth::new(CHUNK_DEPTH));
        let mut interner = world.resource_mut::<VoxelInterner>();
        for x in 0..axis {
            for z in 0..axis {
                tree.set(
                    interner.inner_mut(),
                    IVec3::new(x, FLOOR_TOP - 1, z),
                    STONE_BLOCK,
                );
            }
        }
        world
            .get_mut::<VoxVolume>(self.terrain)
            .unwrap()
            .insert_chunk(key, tree);
        world
            .resource_mut::<KeyedStateTable<(BodyKey, ChunkKey), GenState>>()
            .advance((self.body, key), GenState::Determined)
            .unwrap();
        // 手工注入的地形也走真实驻留票号：先建立请求并让 Residency Collect 发号。
        world
            .resource_mut::<PinRequests>()
            .pin(u32::MAX, 0, self.body, key, Residency::Data);
        if world
            .resource::<ResidencyTable>()
            .partition_generation(self.body, key)
            .is_none()
        {
            world.run_schedule(FixedUpdate);
        }
        let generation = world
            .resource::<ResidencyTable>()
            .partition_generation(self.body, key);
        world.write_message(ChunkReached {
            body: self.body,
            key,
            level: Residency::Data,
            generation,
        });
    }

    fn server_avatar(&self, id: StableEntityId) -> Option<Entity> {
        self.server
            .world()
            .resource::<StableEntityIndex>()
            .entity(id)
    }

    fn deliver(&mut self) {
        self.server.exchange_with_client(&mut self.client);
        self.client.update();
    }

    fn server_step(&mut self) {
        step(&mut self.server);
        self.deliver();
    }

    fn admit(&mut self, x: f32) -> (Entity, Entity) {
        let id = self.queue(x).expect("connection can reserve a character");
        assert!(
            self.queue(x).is_none(),
            "cannot reserve two avatars for one owner"
        );
        self.client
            .insert_resource(LocalNetworkPlayer { id, source: SOURCE });
        self.server_step();
        assert!(
            self.server_avatar(id).is_none(),
            "missing ground cannot admit a player"
        );
        self.resolve_floor(FIRST);
        // Installing the data/shape is not yet a physics acknowledgment.
        self.server.world_mut().run_schedule(FixedUpdate);
        assert!(self.server_avatar(id).is_none());
        for _ in 0..16 {
            self.server_step();
            if self.server_avatar(id).is_some() {
                break;
            }
        }
        let authority = self
            .server_avatar(id)
            .expect("the ready floor admits the player");
        self.server
            .world_mut()
            .resource_mut::<CompiledServerScope>()
            .allow(id, self.connection);
        for _ in 0..16 {
            self.server_step();
            if find_replica(&mut self.client, id)
                .is_some_and(|entity| self.client.world().get::<LocalPlayer>(entity).is_some())
            {
                break;
            }
        }
        let world = self.client.world_mut();
        let owner = world
            .query_filtered::<Entity, With<LocalPlayer>>()
            .single(world)
            .unwrap();
        assert!(world.get::<RigidBody>(owner).is_none());
        assert!(self.server.world().get::<LocalPlayer>(authority).is_none());
        assert!(self
            .server
            .world()
            .get::<ActorFootprint>(authority)
            .is_some());
        assert_eq!(
            self.server.world().get::<BodyRef>(authority).unwrap().0,
            self.body
        );
        assert_eq!(self.packet(owner).motion, AvatarMotion::ServerOnly);
        assert!((motion(&self.server, authority).translation.y - surface()).abs() < 0.02);
        (authority, owner)
    }

    fn input(&mut self, held: &[&str], pressed: &[&str], axis: (f32, f32), look_x: f32) -> u32 {
        let (frame, _) = RawInputFrame::from_names::<CoreActions>(
            held.iter().copied(),
            pressed.iter().copied(),
            [],
            axis,
            (look_x, 0.0),
            0,
            0,
        );
        self.client
            .world()
            .resource::<InputStaging>()
            .submit(SOURCE, frame);
        step(&mut self.client);
        self.client.world().resource::<SimulationTick>().0
    }

    fn packet(&self, owner: Entity) -> AuthoritativeSnapshot {
        *self
            .client
            .world()
            .get::<AuthoritativeSnapshot>(owner)
            .unwrap()
    }

    fn assert_committed(&self, authority: Entity, owner: Entity, ack: u32) -> Snapshot {
        let m = motion(&self.server, authority);
        let entity = self.server.world().entity(authority);
        assert_eq!(m.velocity, entity.get::<LinearVelocity>().unwrap().0);
        let packet = self.packet(owner);
        assert_eq!(
            packet.state, m,
            "capture must sample the post-guard rigid body"
        );
        assert_eq!(
            motion(&self.client, owner),
            m,
            "corrected owner must use the committed pose"
        );
        let advance = self
            .client
            .world()
            .get::<OwnerInputAck>(owner)
            .filter(|a| a.pose_tick == packet.tick)
            .map(|a| a.input_tick);
        assert_eq!(advance.or(packet.input_tick), Some(ack));
        m
    }
}

#[test]
fn streamed_owner_turns_locally_and_walks_and_jumps_on_authority() {
    let mut session = Session::new();
    let (authority, owner) = session.admit(6.0);
    let origin = motion(&session.client, owner);
    let ack = session.input(&["move_forward"], &[], (0.0, 1.0), 524.0);
    let pending = motion(&session.client, owner);
    assert_eq!(
        pending.translation, origin.translation,
        "no blind position prediction"
    );
    assert!(
        pending.yaw < -1.5,
        "look must respond before a network round trip"
    );
    session.deliver();
    session.server_step();
    let moved = session.assert_committed(authority, owner, ack);
    let dx = moved.translation.x - origin.translation.x;
    assert!(
        (0.05..0.10).contains(&dx),
        "shared 6.5 m/s capsule driver: dx={dx}"
    );
    assert!((moved.translation.z - origin.translation.z).abs() < 0.01);

    let ack = session.input(&["jump"], &["jump"], (0.0, 0.0), 0.0);
    session.deliver();
    session.server_step();
    let jump = session.assert_committed(authority, owner, ack);
    assert!(jump.translation.y > moved.translation.y + 0.06);
    assert!(jump.velocity.y > 5.0);
    let jump_tick = session.packet(owner).tick;
    let held = session.input(&["jump"], &[], (0.0, 0.0), 0.0);
    assert_eq!(
        motion(&session.client, owner),
        jump,
        "unacked input must not damp or integrate Y"
    );
    session.deliver();
    session.server_step();
    assert!(session.assert_committed(authority, owner, held).velocity.y < jump.velocity.y);
    for _ in 0..5 {
        session.server_step();
    }
    assert!(session.packet(owner).tick > jump_tick);
    assert_eq!(
        session.packet(owner).input_tick,
        Some(held),
        "gravity does not advance client ack"
    );
    for _ in 0..90 {
        session.server_step();
    }
    let landed = session.assert_committed(authority, owner, held);
    assert!((landed.translation.y - surface()).abs() < 0.02 && landed.velocity.y.abs() < 0.1);
}

#[test]
fn revoked_pending_avatar_does_not_spawn_after_reauthorization() {
    let mut session = Session::new();
    let stale = session.queue(6.0).unwrap();
    let connection = session.connection;
    session
        .server
        .world_mut()
        .entity_mut(connection)
        .remove::<AuthorizedClient>();
    assert!(session.queue(6.0).is_none());
    session
        .server
        .world_mut()
        .entity_mut(connection)
        .insert(AuthorizedClient);
    let next = session
        .queue(6.0)
        .expect("the old reservation was cancelled");
    assert_ne!(stale, next);
    session.resolve_floor(FIRST);
    for _ in 0..16 {
        session.server_step();
    }
    assert!(session.server_avatar(stale).is_none());
    assert!(session.server_avatar(next).is_some());
}

#[test]
fn timed_out_pending_avatar_releases_request_and_blocks_stale_spawn() {
    let mut session = Session::with_player_timeout(Some(4));
    let stale = session.queue(6.0).unwrap();
    for _ in 0..6 {
        session.server_step();
    }
    assert!(session.server_avatar(stale).is_none());
    session
        .server
        .world_mut()
        .resource_mut::<ActorAdmissionConfig>()
        .player_timeout_ticks = None;
    let next = session
        .queue(6.0)
        .expect("timeout releases the player admission slot");
    assert_ne!(stale, next);
    session.resolve_floor(FIRST);
    for _ in 0..16 {
        session.server_step();
    }
    assert!(session.server_avatar(stale).is_none());
    assert!(session.server_avatar(next).is_some());
}

#[test]
fn streamed_owner_cannot_cross_unready_data_and_resumes_when_ready() {
    let mut session = Session::new();
    let (authority, owner) = session.admit(chunk_span() - 0.58);
    let mut last_ack = 0;
    for _ in 0..12 {
        last_ack = session.input(&["move_right"], &[], (1.0, 0.0), 0.0);
        session.deliver();
        session.server_step();
    }
    let stopped = session.assert_committed(authority, owner, last_ack);
    assert_eq!(stopped.velocity, Vec3::ZERO);
    assert!(stopped.translation.x < chunk_span() - 0.39);
    let residency = session.server.world().resource::<ResidencyTable>();
    assert!(
        residency.target(session.body, NEXT) >= Residency::Data,
        "rejected movement pins its path"
    );
    assert_eq!(residency.reached(session.body, NEXT), Residency::None);

    session.resolve_floor(NEXT);
    for _ in 0..12 {
        last_ack = session.input(&["move_right"], &[], (1.0, 0.0), 0.0);
        session.deliver();
        session.server_step();
    }
    let crossed = session.assert_committed(authority, owner, last_ack);
    assert!(
        crossed.translation.x > chunk_span() + 0.1,
        "ready neighbor is traversable: {crossed:?}"
    );
    assert!((crossed.translation.y - surface()).abs() < 0.02);
}
