//! 体素视图的玩家和相机。流式世界先请求落点，准备好后才创建玩家刚体；
//! 急切生成的 demo 保留原来的落地演示。只读会话只有视图，不创建角色。

use bevy::prelude::*;
use game_engine::identity::{StableEntityIndex, StableIdWorldExt};
use game_engine::residency::{BodyRef, Observer};
use game_engine::voxel::{
    CoefficientCombine, Collider, Friction, LinearVelocity, LockedAxes, Restitution, RigidBody,
    SleepingDisabled, VoxVolume,
};

use crate::dev::spawn_local_player;
use crate::gameplay::{spawn_camera_rig, Facing};
use crate::input::control::InputSourceId;
use crate::static_data::voxel::{DEFAULT_BIOME, DEFAULT_VOXEL_SIZE};
use crate::voxel::terrain::generation::WorldGenerator;
use crate::voxel::terrain::TerrainConfig;
use crate::world::actor::{ActorFootprint, ActorSpawnQueue, ActorSpawnRequest};
use crate::world::streaming::{
    logic_pos_for_transform, single_terrain_body, PassiveStreamingView, StreamingPlayerConfig,
};
use crate::world::{IslandRegistry, ReadOnlySession, WorldSeed};

/// 体素 demo 观察者的输入源 ID。
pub const VOXEL_VIEWER_SOURCE: InputSourceId = InputSourceId(4);

/// 玩家胶囊半径 / 长度（与 gameplay_test 一致：总高 1.7m）。
const PLAYER_CAPSULE_RADIUS: f32 = 0.35;
const PLAYER_CAPSULE_LENGTH: f32 = 1.0;
const PLAYER_CAPSULE_CENTER_Y: f32 = 0.85;

/// 体素 demo 观察者插件。
pub struct VoxelViewerPlugin;

impl Plugin for VoxelViewerPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(PostStartup, spawn_voxel_viewer);
    }
}

fn spawn_voxel_viewer(world: &mut World) {
    let Some(config) = world.get_resource::<TerrainConfig>().copied() else {
        return;
    };

    if world.contains_resource::<ActorSpawnQueue>() {
        request_streaming_viewer(world, config);
    } else {
        let surface = surface_estimate(
            WorldSeed(config.seed),
            DEFAULT_BIOME,
            DEFAULT_VOXEL_SIZE.to_num::<f32>(),
        );
        spawn_viewer_at(world, surface + Vec3::Y);
    }
}

fn surface_estimate(seed: WorldSeed, biome: crate::world::BiomeId, voxel: f32) -> Vec3 {
    let surface = WorldGenerator::new(seed, biome).column_surface(0, 0).max(1);
    Vec3::new(0.5 * voxel, surface as f32 * voxel, 0.5 * voxel)
}

fn request_streaming_viewer(world: &mut World, config: TerrainConfig) {
    let Some(body) = single_terrain_body(world.resource::<IslandRegistry>()) else {
        return;
    };
    let Some(voxel) = world
        .resource::<StableEntityIndex>()
        .entity(body.stable_id())
        .and_then(|root| world.get::<VoxVolume>(root))
        .map(|volume| volume.voxel_size.to_num::<f32>())
    else {
        return;
    };
    let surface = surface_estimate(*world.resource::<WorldSeed>(), config.biome, voxel);
    if world.contains_resource::<ReadOnlySession>() {
        let radius = world
            .resource::<StreamingPlayerConfig>()
            .render_radius_chunks;
        let (camera, _) = spawn_camera_rig(world);
        world.entity_mut(camera).insert((
            Transform::from_translation(surface + Vec3::Y),
            PassiveStreamingView,
            BodyRef(body),
            Observer { radius },
            logic_pos_for_transform(surface),
        ));
        return;
    }
    let r = PLAYER_CAPSULE_RADIUS;
    let height = 2.0 * PLAYER_CAPSULE_CENTER_Y;
    let footprint = ActorFootprint::new(Vec3::new(-r, 0.0, -r), Vec3::new(r, height, r));
    world
        .resource_mut::<ActorSpawnQueue>()
        .push(ActorSpawnRequest::new(body, footprint, surface, spawn_viewer_at).on_ground());
}

fn spawn_viewer_at(world: &mut World, feet: Vec3) -> Entity {
    let (player, _) = spawn_local_player!(
        world,
        position = feet,
        source = VOXEL_VIEWER_SOURCE,
        observer = 80.0,
        extra = (
            RigidBody::Dynamic,
            LockedAxes::ROTATION_LOCKED,
            SleepingDisabled,
            LinearVelocity::ZERO,
        ),
    );

    // 俯视地表：相机在玩家脚下原点 + 眼高，pitch 为负表示低头。
    world.entity_mut(player).insert(Facing {
        yaw: 0.0,
        pitch: -0.45,
    });

    world.spawn((
        Collider::capsule(PLAYER_CAPSULE_RADIUS, PLAYER_CAPSULE_LENGTH),
        Friction::ZERO.with_combine_rule(CoefficientCombine::Min),
        Restitution::ZERO.with_combine_rule(CoefficientCombine::Min),
        Transform::from_xyz(0.0, PLAYER_CAPSULE_CENTER_Y, 0.0),
        ChildOf(player),
    ));

    spawn_camera_rig(world);
    player
}
