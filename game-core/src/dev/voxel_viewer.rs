//! 体素视图的玩家和相机。流式世界先请求落点，准备好后才创建玩家刚体；
//! 急切生成的 demo 保留原来的落地演示。只读会话只有视图，不创建角色。

use bevy::prelude::*;
use game_engine::body_key::BodyKey;
use game_engine::identity::{StableEntityId, StableEntityIndex, StableIdWorldExt};
use game_engine::presentation::{PresentedTransform, RenderTransform};
use game_engine::residency::{BodyRef, Observer};
use game_engine::voxel::{LinearVelocity, VoxVolume};

use crate::dev::spawn_local_player;
use crate::gameplay::physics_player::{
    attach_player_capsule, player_footprint, PhysicsPlayerPlugin, PlayerCollider,
};
use crate::gameplay::{spawn_camera_rig, Facing, Velocity};
use crate::input::control::{ControlledBy, InputSourceId, LocalPlayer};
use crate::rules::RuleSaveSession;
use crate::static_data::voxel::{DEFAULT_BIOME, DEFAULT_VOXEL_SIZE};
use crate::voxel::terrain::generation::WorldGenerator;
use crate::voxel::terrain::TerrainConfig;
use crate::world::actor::{ActorSpawnQueue, ActorSpawnRequest};
use crate::world::save::{PendingViewerSpawn, SaveBlocked};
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
    if world.contains_resource::<SaveBlocked>() {
        return;
    }
    let Some(body) = single_terrain_body(world.resource::<IslandRegistry>()) else {
        return;
    };
    if !world.contains_resource::<ReadOnlySession>()
        && !world.contains_resource::<PendingViewerSpawn>()
        && world
            .get_resource::<RuleSaveSession>()
            .is_some_and(|session| session.0.is_some())
    {
        // 打开存档时，玩家缺席也是有效状态（例如已死亡），不能回退到生成请求。
        restore_streaming_viewer(world, body);
        return;
    }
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

fn restore_streaming_viewer(world: &mut World, body: BodyKey) {
    let mut players = world.query_filtered::<(
        Entity,
        &StableEntityId,
        &ControlledBy,
        &Transform,
        &Velocity,
    ), (With<LocalPlayer>, Without<PlayerCollider>)>();
    let Ok((player, &id, control, transform, velocity)) = players.single(world) else {
        return;
    };
    if control.source != VOXEL_VIEWER_SOURCE {
        return;
    }
    let feet = transform.translation;
    let linear = velocity.linear;
    let radius = world
        .resource::<StreamingPlayerConfig>()
        .render_radius_chunks;
    let mut presented = PresentedTransform::default();
    let sample = RenderTransform::from_translation(feet);
    presented.set_sampled(sample, sample);
    world.entity_mut(player).insert_if_new((
        super::spawn::local_player_support(80.0),
        crate::privacy::CoreRequiredPerception::new(0b0100),
        presented,
        player_footprint(),
        BodyRef(body),
        Observer { radius },
        logic_pos_for_transform(feet),
    ));
    super::spawn::bind_local_player(world, player, id, VOXEL_VIEWER_SOURCE);
    finish_viewer(world, player);
    // 胶囊装配默认静止，首个物理步须沿用归档的逻辑速度。
    world.entity_mut(player).insert(LinearVelocity(linear));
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
    world.remove_resource::<PendingViewerSpawn>();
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
    use crate::{
        gameplay::{survival::Hunger, CameraFlag},
        input::{control::ControlsEntity, snapshot::PlayerInput},
        privacy::ExactHealth,
        world::{Island, IslandId},
    };
    use game_engine::{identity::StableIdPlugin, save::FrozenWorld};

    fn opened_stream() -> App {
        let mut app = App::new();
        app.add_plugins(StableIdPlugin)
            .init_resource::<ActorSpawnQueue>()
            .init_resource::<StreamingPlayerConfig>()
            .init_resource::<TerrainConfig>()
            .insert_resource(WorldSeed(1))
            .insert_resource(RuleSaveSession(Some(FrozenWorld {
                definition_version: 1,
                definition_fingerprint: [1; 32],
                sections: vec![],
            })));
        let world = app.world_mut();
        let (_, body) = world.spawn_stable(VoxVolume::new(DEFAULT_VOXEL_SIZE));
        let mut islands = IslandRegistry::new();
        islands.insert(IslandId(body.0), Island::default());
        world.insert_resource(islands);
        world.clear_trackers();
        app
    }

    #[test]
    fn pending_spawn_resumes_without_discarding_the_preloaded_archive() {
        let mut app = opened_stream();
        let world = app.world_mut();
        world.insert_resource(PendingViewerSpawn);
        spawn_voxel_viewer(world);
        assert!(world.is_resource_changed::<ActorSpawnQueue>());
        assert!(world.contains_resource::<PendingViewerSpawn>());
        assert!(world.resource::<RuleSaveSession>().0.is_some());
    }

    #[test]
    fn opened_stream_without_player_never_requests_respawn() {
        let mut app = opened_stream();
        let world = app.world_mut();
        spawn_voxel_viewer(world);
        assert!(!world.is_resource_changed::<ActorSpawnQueue>());
        assert_eq!(world.query::<&LocalPlayer>().iter(world).count(), 0);

        world.insert_resource(RuleSaveSession(None));
        spawn_voxel_viewer(world);
        assert!(world.is_resource_changed::<ActorSpawnQueue>());
    }

    #[test]
    fn opened_stream_rebinds_original_player_once_without_resetting_state() {
        let mut app = opened_stream();
        let world = app.world_mut();
        let feet = Vec3::new(34.0, 5.0, -8.0);
        let linear = Vec3::new(1.0, -2.0, 0.0);
        let input = PlayerInput {
            held: 1,
            ..default()
        };
        let health = ExactHealth {
            current: 3,
            max: 10,
        };
        let hunger = Hunger::new(0, 10).unwrap();
        let (player, id) = world.spawn_stable((
            LocalPlayer,
            ControlledBy {
                source: VOXEL_VIEWER_SOURCE,
            },
            Transform::from_translation(feet),
            Velocity { linear },
            input,
            health,
            hunger,
        ));
        // 不安装 ActorRuntime，确保装配不会重新创建角色实例。
        spawn_voxel_viewer(world);
        spawn_voxel_viewer(world);
        assert!(!world.is_resource_changed::<ActorSpawnQueue>());
        assert_eq!(
            world
                .query::<&ControlsEntity>()
                .single(world)
                .unwrap()
                .target,
            id
        );
        assert_eq!(world.query::<&CameraFlag>().iter(world).count(), 1);
        let player = world.entity(player);
        assert_eq!(player.get::<ExactHealth>(), Some(&health));
        assert_eq!(player.get::<Hunger>(), Some(&hunger));
        assert_eq!(player.get::<PlayerInput>(), Some(&input));
        assert_eq!(player.get::<LinearVelocity>().unwrap().0, linear);
        assert_eq!(
            player.get::<PresentedTransform>().unwrap().curr.position,
            feet.to_array()
        );
        assert!(player.contains::<PlayerCollider>());
        assert!(player.contains::<crate::world::actor::ActorFootprint>());
        assert!(player.contains::<BodyRef>());
        assert!(player.contains::<Observer>());
    }
}
