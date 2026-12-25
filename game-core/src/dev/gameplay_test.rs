//! 游戏内容测试场景：可站立的体素平台 + 带碰撞的玩家。
//!
//! 与 [`crate::dev::demo`] 的区别：这里没有游荡实体 / 隐私演示，只验证「游戏内容」
//! 最基本的两件事：
//!
//! - **平台**：`VoxVolume` + `VoxelCollider` + `RigidBody::Static`，既通过
//!   `VoxChunkGroupRaw` 下发可见几何，又参与 avian 物理；
//! - **玩家**：`LocalPlayer` + 动态刚体 + 胶囊碰撞体（碰撞体是脚底原点实体下的
//!   子实体，保持 CameraPlugin / Prediction 使用的「Transform = 脚底」约定），
//!   WASD / Space 驱动水平速度与跳跃，会真实站在平台表面并被平台挡住。
//!
//! 启动：Godot 场景 `test/gameplay_test.tscn`（`mode = gameplay_test`）。
//!
//! 生产项目可以整体删除本模块（与 `dev::demo` / `dev::perf` 同一约定）。

use std::collections::BTreeMap;

use bevy::prelude::*;
use game_engine::identity::StableIdWorldExt;
use game_engine::presentation::voxel::extract_raw_halo;
use game_engine::presentation::RenderTransform;
use game_engine::spatial::Size;
use game_engine::voxel::{
    ChunkKey, Lod, MaxDepth, MeshBlock, Neighbourhood, RigidBody, VoxOpsWrite, VoxTree, VoxVolume,
    VoxelCollider, VoxelInterner, CHUNK_DEPTH,
};

use super::spawn_local_player;
use crate::gameplay::physics_player::{attach_player_capsule, PhysicsPlayerPlugin};
use crate::gameplay::spawn_camera_rig;
use crate::input::control::InputSourceId;
use crate::presentation::voxel_mesh::VoxChunkGroupRaw;
use crate::presentation::PresentedTransform;
use crate::static_data::voxel::{DEFAULT_VOXEL_SIZE, GRASS_BLOCK};

/// 测试场景输入源 ID。
pub const GAMEPLAY_TEST_SOURCE: InputSourceId = InputSourceId(3);

/// 平台：一个 32 x 4 x 32 体素的基础块（约 14.4 m x 1.8 m x 14.4 m）。
pub const PLATFORM_HEIGHT_VOXELS: i32 = 4;

/// 游戏内容测试场景插件。
pub struct GameplayTestPlugin;

impl Plugin for GameplayTestPlugin {
    fn build(&self, app: &mut App) {
        PhysicsPlayerPlugin::install(app);
        crate::actor::ensure_actor_plugin(app);
        app.add_systems(Startup, spawn_gameplay_test_world);
    }
}

/// 建场景：静态体素平台 + 本地玩家 + 相机。
fn spawn_gameplay_test_world(world: &mut World) {
    spawn_platform(world);

    // 平台顶面 = 4 体素 * 0.45 m = 1.8 m。玩家脚底从 2.05 m 落下，
    // 确保第一帧不会和平台穿插。
    let (player, _) = spawn_local_player!(
        world,
        position = Vec3::new(7.2, 2.05, 7.2),
        source = GAMEPLAY_TEST_SOURCE,
        observer = 80.0,
        extra = (),
    );
    attach_player_capsule(world, player);

    // 与 demo 一样：相机实体由 CameraPlugin 跟随本地玩家。
    spawn_camera_rig(world);
}

/// 生成体素平台，同时挂碰撞、静态刚体和 RawVoxelGroups 可见几何。
fn spawn_platform(world: &mut World) {
    let key = ChunkKey::new(0, 0, 0);

    let (volume, raw) = {
        let mut interner = world.resource_mut::<VoxelInterner>();
        let mut tree = VoxTree::<u8>::new(MaxDepth::new(CHUNK_DEPTH));
        for x in 0..32 {
            for y in 0..PLATFORM_HEIGHT_VOXELS {
                for z in 0..32 {
                    let _ = tree.set(interner.inner_mut(), IVec3::new(x, y, z), GRASS_BLOCK);
                }
            }
        }
        // 单块 halo：块外按空气处理，平台顶面 / 侧面才能正确封边。
        let raw = extract_raw_halo(
            &tree,
            interner.inner(),
            MeshBlock::new(key, Lod::new(0)),
            Neighbourhood::none(),
        );
        let mut volume = VoxVolume::new(DEFAULT_VOXEL_SIZE);
        volume.insert_chunk(key, tree);
        (volume, raw)
    };

    let mut chunks = BTreeMap::new();
    chunks.insert(key, (raw, 0u8));

    let mut presented = PresentedTransform::default();
    let origin = Vec3::ZERO;
    presented.set_sampled(
        RenderTransform::from_translation(origin),
        RenderTransform::from_translation(origin),
    );

    world.spawn_stable((
        VoxChunkGroupRaw { lod: 0, chunks },
        volume,
        VoxelCollider,
        RigidBody::Static,
        Transform::from_translation(origin),
        Size(None),
        presented,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use game_engine::identity::StableIdPlugin;
    use game_engine::voxel::{Collider, ColliderOf, VoxelCollisionChunk, VoxelPlugin};

    use crate::gameplay::physics_player::PlayerCollider;
    use crate::input::control::LocalPlayer;

    /// 无头 update 至少推进一个 fixed step（与 game-engine 的碰撞测试同一做法）。
    fn run_fixed_update(app: &mut App) {
        let step = app.world().resource::<Time<Fixed>>().timestep();
        app.world_mut()
            .resource_mut::<Time<Fixed>>()
            .accumulate_overstep(step);
        app.update();
    }

    #[test]
    fn scene_spawns_visible_platform_and_player_with_collision() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(StableIdPlugin);
        app.add_plugins(VoxelPlugin::default());
        app.add_plugins(game_engine::voxel::VoxelCollisionPlugin::default());
        app.add_plugins(GameplayTestPlugin);
        // Avian 在 Plugin::finish 注册诊断资源；只跑 update() 的测试必须显式 finish。
        app.finish();
        app.update(); // Startup：建平台 / 玩家 / 相机。

        // 平台：同一实体既可见（RawVoxelGroups 载荷）又带碰撞 / 静态刚体。
        let mut platform_query = app
            .world_mut()
            .query::<(&VoxVolume, &VoxChunkGroupRaw, &RigidBody)>();
        let platforms: Vec<_> = platform_query
            .iter(app.world())
            .filter(|(_, raw, body)| **body == RigidBody::Static && !raw.chunks.is_empty())
            .collect();
        assert_eq!(platforms.len(), 1, "测试场景必须恰有一个可见体素平台");

        // 可见性：平台下发的 34³ 原始体素必须能 mesh 出至少一个矩形。
        let (_, raw, _) = platforms[0];
        let (blocks, skirt_mask) = raw.chunks.values().next().expect("平台必须有体素块");
        let words = game_engine::presentation::voxel::mesh_raw_halo_with_skirts(
            raw.lod,
            blocks.as_slice(),
            *skirt_mask,
        );
        assert!(!words.is_empty(), "平台原始体素必须能 mesh 出可见几何");

        // 玩家：根实体是动态刚体，碰撞体是挂在同一 body 上的子实体。
        let player = {
            let mut query = app
                .world_mut()
                .query_filtered::<Entity, With<LocalPlayer>>();
            query.single(app.world()).expect("测试场景必须有本地玩家")
        };
        let collider_entity = app
            .world()
            .entity(player)
            .get::<PlayerCollider>()
            .expect("玩家必须记录碰撞体实体")
            .0;
        assert!(
            app.world()
                .entity(collider_entity)
                .get::<Collider>()
                .is_some(),
            "玩家碰撞体必须带 avian Collider"
        );
        assert_eq!(
            app.world()
                .entity(collider_entity)
                .get::<ColliderOf>()
                .expect("玩家碰撞体必须挂到玩家刚体上")
                .body,
            player
        );

        // 跑 60 个逻辑 tick：派生平台 chunk 碰撞体，并让玩家落到平台表面。
        for _ in 0..60 {
            run_fixed_update(&mut app);
        }

        let mut chunks = app.world_mut().query::<&VoxelCollisionChunk>();
        assert!(
            chunks.iter(app.world()).count() >= 1,
            "体素平台必须派生出至少一个 chunk 碰撞体"
        );

        let y = app
            .world()
            .entity(player)
            .get::<Transform>()
            .expect("玩家必须有 Transform")
            .translation
            .y;
        assert!(y > 1.7, "玩家不能穿过平台顶面（y={y}）");
        assert!(y < 3.0, "玩家应该落到平台附近（y={y}）");
    }
}
