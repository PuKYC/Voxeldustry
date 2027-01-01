//! 体素视图的玩家和相机。流式世界先请求落点，准备好后才创建玩家刚体；
//! 急切生成的 demo 保留原来的落地演示。只读会话只有视图，不创建角色。

use bevy::prelude::*;
use game_engine::body_key::BodyKey;
use game_engine::identity::{StableEntityIndex, StableIdWorldExt};
use game_engine::residency::{BodyRef, Observer};
use game_engine::voxel::VoxVolume;

use crate::dev::spawn_local_player;
use crate::gameplay::physics_player::{
    attach_player_capsule, player_footprint, PhysicsPlayerPlugin,
};
use crate::gameplay::{spawn_camera_rig, Facing};
use crate::input::control::InputSourceId;
use crate::static_data::voxel::{DEFAULT_BIOME, DEFAULT_VOXEL_SIZE};
use crate::voxel::terrain::generation::WorldGenerator;
use crate::voxel::terrain::TerrainConfig;
use crate::world::actor::{ActorSpawnQueue, ActorSpawnRequest};
use crate::world::streaming::{
    logic_pos_for_transform, single_terrain_body, PassiveStreamingView, StreamingPlayerConfig,
};
use crate::world::{IslandRegistry, ReadOnlySession, WorldSeed};

/// 体素 demo 观察者的输入源 ID。
pub const VOXEL_VIEWER_SOURCE: InputSourceId = InputSourceId(4);

/// 体素 demo 观察者插件。
pub struct VoxelViewerPlugin;

impl Plugin for VoxelViewerPlugin {
    fn build(&self, app: &mut App) {
        crate::actor::ensure_actor_plugin(app);
        app.add_systems(PostStartup, spawn_voxel_viewer);
        if !app.world().contains_resource::<ReadOnlySession>() {
            PhysicsPlayerPlugin::install(app);
        }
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
            world,
            WorldSeed(config.seed),
            DEFAULT_BIOME,
            DEFAULT_VOXEL_SIZE.to_num::<f32>(),
        );
        spawn_viewer_at(world, surface + Vec3::Y);
    }
}

fn surface_estimate(
    world: &World,
    seed: WorldSeed,
    biome: crate::world::BiomeId,
    voxel: f32,
) -> Vec3 {
    let surface = WorldGenerator::new(seed, biome)
        .with_tables(world.get_resource())
        .column_surface(0, 0)
        .max(1);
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
    let surface = surface_estimate(world, *world.resource::<WorldSeed>(), config.biome, voxel);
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
    world.resource_mut::<ActorSpawnQueue>().push(
        ActorSpawnRequest::new(body, player_footprint(), surface, spawn_viewer_at).on_ground(),
    );
}

fn spawn_viewer_at(world: &mut World, feet: Vec3) -> Entity {
    let (player, _) = spawn_local_player!(
        world,
        position = feet,
        source = VOXEL_VIEWER_SOURCE,
        observer = 80.0,
        extra = (),
    );
    finish_viewer(world, player);
    player
}

fn finish_viewer(world: &mut World, player: Entity) {
    attach_player_capsule(world, player);
    // 俯视地表：相机在玩家脚下原点 + 眼高，pitch 为负表示低头。
    world.entity_mut(player).insert_if_new(Facing {
        yaw: 0.0,
        pitch: -0.45,
    });

    spawn_camera_rig(world);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::control::LocalPlayer;
    use crate::world::{Island, IslandId};
    use game_engine::identity::StableIdPlugin;

    fn streaming_app() -> App {
        let mut app = App::new();
        app.add_plugins(StableIdPlugin)
            .init_resource::<ActorSpawnQueue>()
            .init_resource::<StreamingPlayerConfig>()
            .init_resource::<TerrainConfig>()
            .insert_resource(WorldSeed(1));
        let world = app.world_mut();
        let (_, body) = world.spawn_stable(VoxVolume::new(DEFAULT_VOXEL_SIZE));
        let mut islands = IslandRegistry::new();
        islands.insert(IslandId(body.0), Island::default());
        world.insert_resource(islands);
        world.clear_trackers();
        app
    }

    #[test]
    fn streaming_viewer_requests_spawn_without_saved_session() {
        let mut app = streaming_app();
        let world = app.world_mut();
        spawn_voxel_viewer(world);
        assert!(
            world.is_resource_changed::<ActorSpawnQueue>(),
            "无盘流式应直接请求玩家出生，不再回退旧存档恢复"
        );
        assert_eq!(world.query::<&LocalPlayer>().iter(world).count(), 0);
    }
}
