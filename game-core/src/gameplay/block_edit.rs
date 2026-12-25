//! 方块编辑玩法：破坏 / 放置（最小闭环）。
//!
//! ## 数据流
//!
//! 1. 每 tick 从相机取一条射线（`VoxelRay::from_transform`）；
//! 2. [`pick_nearest_with_tables`] 在触及距离内对所有带 `VoxVolume` 的 body 做 DDA；
//! 3. 同一命中同时驱动本地玩家的 [`VoxelTarget`] 轮廓和 [`InteractionHint`]：
//!    命中时 Godot 主按钮把 attack 解析成 break_block；未命中则清除轮廓和 BLOCK 上下文；
//! 4. 若本 tick 有 `break_block` / `place_block` 按下边沿，且冷却已过：
//!    - 破坏：命中格写空气；
//!    - 放置：命中面外一格写当前方块，并拒绝与玩家碰撞体重叠的格子。
//!
//! 写入统一走 `VoxelChangeBuffer`，由引擎 `VoxelSet::Apply` 应用到
//! `VoxVolume`、标脏并驱动碰撞 / 网格刷新。本模块不直接改体素树，也不复制
//! chunk 映射逻辑。
//!
//! ## 范围
//!
//! 单机本地。没有预测回滚、掉落物、背包；当前方块先是资源里的一个写死值
//! （[`SelectedBlock`]），以后接物品系统时替换读取来源即可。

use bevy::ecs::system::SystemParam;
use bevy::prelude::*;
use game_engine::input::actions::ActionId;
use game_engine::input::SimulationTick;
use game_engine::voxel::{
    chunk_voxels_per_axis, ChunkKey, VoxInterner, VoxOpsRead, VoxVolume, VoxelChangeBuffer,
    VoxelInterner, VoxelSet,
};

use game_engine::actor::{ActorEffects, ActorInstance, ActorRuntime};

use crate::gameplay::{camera_system, CameraFlag, GameplaySet};
use crate::input::control::LocalPlayer;
use crate::presentation::payload::{
    InteractionHint, VoxelTarget, INTERACTION_TARGET_BLOCK, INTERACTION_TARGET_NONE,
};
use crate::static_data::voxel::{AIR_BLOCK, GRASS_BLOCK};
use crate::static_data::ObjectTables;
use crate::voxel::pick::{
    pick_nearest_with_tables, VoxelPickHit, VoxelRay, DEFAULT_PICK_DISTANCE_M,
};

/// `break_block` 的通道位（见 `input::actions::ACTION_TABLE`）。
#[allow(dead_code)]
pub const BREAK_BLOCK_BIT: u64 = 1 << 9;
/// `place_block` 的通道位。
#[allow(dead_code)]
pub const PLACE_BLOCK_BIT: u64 = 1 << 14;

/// `attack` 的 ActionId（无方块目标时的提示）。
const ATTACK_ACTION: ActionId = ActionId(9);
/// `break_block` 的 ActionId（有方块目标时的提示）。
const BREAK_ACTION: ActionId = ActionId(10);

/// 方块编辑运行参数。
#[derive(Resource, Clone, Copy, Debug, PartialEq)]
pub struct BlockEditConfig {
    /// 触及距离（米），也是 [`InteractionHint`] 的 `enabled` 判据。
    pub reach_m: f32,
    /// 两次编辑之间的最小逻辑 tick 数（0 = 不限制）。
    pub cooldown_ticks: u32,
    /// 放置时的玩家水平半径（米），用于拒绝与玩家重叠的格子。
    pub player_radius_m: f32,
    /// 放置时的玩家高度（米）。
    pub player_height_m: f32,
}

impl Default for BlockEditConfig {
    fn default() -> Self {
        Self {
            reach_m: DEFAULT_PICK_DISTANCE_M,
            // 6 tick @60Hz = 100ms；足以吸收同一帧的重复按下 / 连点抖动。
            cooldown_ticks: 6,
            player_radius_m: 0.35,
            player_height_m: 1.7,
        }
    }
}

/// 当前放置方块。先写死为草方块；接物品系统后由选中槽位更新这个资源。
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectedBlock(pub u8);

impl Default for SelectedBlock {
    fn default() -> Self {
        Self(GRASS_BLOCK)
    }
}

/// 编辑冷却状态。
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockEditCooldown {
    last_tick: Option<u32>,
}

impl BlockEditCooldown {
    /// 距上次编辑是否已经过了 `cooldown_ticks` 个 tick。
    #[must_use]
    pub fn is_ready(&self, tick: u32, cooldown_ticks: u32) -> bool {
        match self.last_tick {
            None => true,
            Some(last) => tick.wrapping_sub(last) >= cooldown_ticks,
        }
    }

    /// 记录一次编辑发生的 tick。
    pub fn mark(&mut self, tick: u32) {
        self.last_tick = Some(tick);
    }
}

/// 方块编辑插件。
pub struct BlockEditPlugin;

impl Plugin for BlockEditPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<BlockEditConfig>()
            .init_resource::<SelectedBlock>()
            .init_resource::<BlockEditCooldown>()
            .init_resource::<SimulationTick>()
            // 相机在 Reaction 更新；编辑必须先读到本 tick 的相机位姿，再把编辑
            // 缓冲交给同一 tick 的 VoxelSet::Apply。
            .add_systems(
                FixedUpdate,
                block_edit_system
                    .in_set(GameplaySet::Reaction)
                    .after(camera_system),
            )
            .configure_sets(FixedUpdate, GameplaySet::Reaction.before(VoxelSet::Apply));
    }
}

type BlockEditPlayers<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Transform,
        Option<&'static ActorInstance>,
        Option<&'static mut InteractionHint>,
        Option<&'static mut VoxelTarget>,
    ),
    (With<LocalPlayer>, Without<super::death::PendingDespawn>),
>;

/// 单机体素拾取、目标提示与编辑的参数包。
#[derive(SystemParam)]
pub struct BlockEditParams<'w, 's> {
    tick: Res<'w, SimulationTick>,
    runtime: Option<Res<'w, ActorRuntime>>,
    effects: Option<Res<'w, ActorEffects>>,
    config: Res<'w, BlockEditConfig>,
    selected: Res<'w, SelectedBlock>,
    tables: Res<'w, ObjectTables>,
    cooldown: ResMut<'w, BlockEditCooldown>,
    interner: Res<'w, VoxelInterner>,
    cameras: Query<'w, 's, &'static Transform, With<CameraFlag>>,
    players: BlockEditPlayers<'w, 's>,
    bodies: Query<'w, 's, (Entity, &'static VoxVolume, &'static GlobalTransform)>,
    edits: Query<'w, 's, &'static mut VoxelChangeBuffer>,
    commands: Commands<'w, 's>,
}

/// 用同一条视线更新目标提示，并在 Actor 执行动作时编辑命中的体素。
pub fn block_edit_system(mut p: BlockEditParams) {
    if p.players.is_empty() {
        return;
    }
    let hit = pick_target(&p);
    let target = hit
        .and_then(|hit| describe_target(&p, hit))
        .unwrap_or_default();
    let actor = publish_aim(&mut p, hit.is_some(), target);
    let (Some(hit), Some((player_entity, player_feet))) = (hit, actor) else {
        return;
    };
    if !p.cooldown.is_ready(p.tick.0, p.config.cooldown_ticks) {
        return;
    }

    let (do_break, do_place) = executed_actions(&p, player_entity);
    if do_break {
        if push_edit(&mut p.edits, hit.body, hit.voxel, AIR_BLOCK) {
            p.cooldown.mark(p.tick.0);
        }
    } else if do_place {
        place_block(&mut p, hit, player_feet);
    }
}

/// 读取本 tick `ActorEffects` 中该玩家已执行的破坏/放置动作；破坏优先。
fn executed_actions(p: &BlockEditParams, entity: Entity) -> (bool, bool) {
    let (Some(runtime), Some(effects)) = (p.runtime.as_deref(), p.effects.as_deref()) else {
        return (false, false);
    };
    (
        super::attack::executed_ability(effects, runtime, entity, "break_block"),
        super::attack::executed_ability(effects, runtime, entity, "place_block"),
    )
}

fn pick_target(p: &BlockEditParams) -> Option<VoxelPickHit> {
    let camera = p.cameras.iter().next()?;
    pick_nearest_with_tables(
        p.interner.inner(),
        VoxelRay::from_transform(camera)?,
        p.config.reach_m,
        p.bodies.iter(),
        &p.tables,
    )
}

fn describe_target(p: &BlockEditParams, hit: VoxelPickHit) -> Option<VoxelTarget> {
    let (_, volume, transform) = p.bodies.get(hit.body).ok()?;
    let voxel_size = volume.voxel_size.to_num::<f32>();
    let affine = transform.affine();
    Some(VoxelTarget {
        active: true,
        origin: affine
            .transform_point3(hit.voxel.as_vec3() * voxel_size)
            .to_array(),
        edge_x: affine.transform_vector3(Vec3::X * voxel_size).to_array(),
        edge_y: affine.transform_vector3(Vec3::Y * voxel_size).to_array(),
        edge_z: affine.transform_vector3(Vec3::Z * voxel_size).to_array(),
    })
}

fn publish_aim(p: &mut BlockEditParams, hit: bool, target: VoxelTarget) -> Option<(Entity, Vec3)> {
    let next_hint = InteractionHint {
        action: if hit { BREAK_ACTION } else { ATTACK_ACTION },
        enabled: hit,
        target: if hit {
            INTERACTION_TARGET_BLOCK
        } else {
            INTERACTION_TARGET_NONE
        },
    };
    let mut actor = None;
    for (entity, transform, instance, hint, previous_target) in &mut p.players {
        if let (Some(instance), Some(runtime)) = (instance, p.runtime.as_deref()) {
            if instance.fault().is_none() && !instance.is_dead(runtime) {
                actor.get_or_insert((entity, transform.translation));
            }
        }
        if let Some(mut hint) = hint {
            hint.set_if_neq(next_hint);
        } else {
            p.commands.entity(entity).insert(next_hint);
        }
        if let Some(mut previous_target) = previous_target {
            previous_target.set_if_neq(target);
        } else if target.active {
            p.commands.entity(entity).insert(target);
        }
    }
    actor
}

fn place_block(p: &mut BlockEditParams, hit: VoxelPickHit, player_feet: Vec3) {
    if p.selected.0 == AIR_BLOCK {
        return;
    }
    let target = hit.voxel + hit.normal;
    let Ok((_, volume, body_transform)) = p.bodies.get(hit.body) else {
        return;
    };
    // 命中面外一格可能属于尚未生成的 chunk，不能写入缺失的目标。
    if !chunk_exists(volume, target) {
        return;
    }
    let current = read_block(volume, p.interner.inner(), target);
    if !p
        .tables
        .block(current)
        .is_some_and(|block| block.block_id() == Some(AIR_BLOCK) || block.replaceable)
    {
        return;
    }
    if !has_support_neighbor(volume, p.interner.inner(), target, &p.tables) {
        debug!(
            "block placement rejected: target {:?} has no supporting neighbor",
            target
        );
        return;
    }
    if placement_overlaps_player(
        body_transform,
        target,
        volume.voxel_size.to_num::<f32>(),
        player_feet,
        p.config.player_radius_m,
        p.config.player_height_m,
    ) {
        debug!(
            "block placement rejected: target {:?} overlaps player at {:?}",
            target, player_feet
        );
        return;
    }
    if push_edit(&mut p.edits, hit.body, target, p.selected.0) {
        p.cooldown.mark(p.tick.0);
    }
}

fn push_edit(
    edits: &mut Query<&mut VoxelChangeBuffer>,
    body: Entity,
    voxel: IVec3,
    value: u8,
) -> bool {
    let Ok(mut buffer) = edits.get_mut(body) else {
        return false;
    };
    buffer.push(voxel.to_array(), value);
    true
}

/// 读一个体素值；chunk 存在但树里没有该格时按空气处理。
fn read_block(volume: &VoxVolume, interner: &VoxInterner<u8>, voxel: IVec3) -> u8 {
    let axis = chunk_voxels_per_axis();
    let key = ChunkKey::new(
        voxel.x.div_euclid(axis),
        voxel.y.div_euclid(axis),
        voxel.z.div_euclid(axis),
    );
    let local = IVec3::new(
        voxel.x.rem_euclid(axis),
        voxel.y.rem_euclid(axis),
        voxel.z.rem_euclid(axis),
    );
    volume
        .get_chunk(&key)
        .and_then(|tree| tree.get(interner, local))
        .unwrap_or(AIR_BLOCK)
}

/// 六个正交邻居里至少一个在运行期表里声明 support = true。
fn has_support_neighbor(
    volume: &VoxVolume,
    interner: &VoxInterner<u8>,
    voxel: IVec3,
    tables: &ObjectTables,
) -> bool {
    const OFFSETS: [IVec3; 6] = [
        IVec3::new(-1, 0, 0),
        IVec3::new(1, 0, 0),
        IVec3::new(0, -1, 0),
        IVec3::new(0, 1, 0),
        IVec3::new(0, 0, -1),
        IVec3::new(0, 0, 1),
    ];
    OFFSETS.iter().any(|offset| {
        let neighbor = read_block(volume, interner, voxel + *offset);
        tables.block(neighbor).is_some_and(|block| block.support)
    })
}

fn chunk_exists(volume: &VoxVolume, voxel: IVec3) -> bool {
    let axis = chunk_voxels_per_axis();
    volume.contains_chunk(&ChunkKey::new(
        voxel.x.div_euclid(axis),
        voxel.y.div_euclid(axis),
        voxel.z.div_euclid(axis),
    ))
}

/// 目标体素的世界 AABB 是否与玩家（脚底原点 + 圆柱近似 AABB）严格相交。
///
/// 用 8 个角点做保守世界 AABB：body 旋转时可能略微高估，但只会更安全地
/// 拒绝放置，不会把方块放进玩家身体里。
#[must_use]
pub fn placement_overlaps_player(
    body_transform: &GlobalTransform,
    voxel: IVec3,
    voxel_size: f32,
    player_feet: Vec3,
    player_radius: f32,
    player_height: f32,
) -> bool {
    if !voxel_size.is_finite() || voxel_size <= 0.0 {
        return true;
    }
    let min_local = voxel.as_vec3() * voxel_size;
    let max_local = (voxel + IVec3::ONE).as_vec3() * voxel_size;
    let mut min = Vec3::splat(f32::INFINITY);
    let mut max = Vec3::splat(f32::NEG_INFINITY);
    for index in 0..8 {
        let x = if index & 1 == 0 {
            min_local.x
        } else {
            max_local.x
        };
        let y = if index & 2 == 0 {
            min_local.y
        } else {
            max_local.y
        };
        let z = if index & 4 == 0 {
            min_local.z
        } else {
            max_local.z
        };
        let world = body_transform.transform_point(Vec3::new(x, y, z));
        min = min.min(world);
        max = max.max(world);
    }

    let player_min = Vec3::new(
        player_feet.x - player_radius,
        player_feet.y,
        player_feet.z - player_radius,
    );
    let player_max = Vec3::new(
        player_feet.x + player_radius,
        player_feet.y + player_height,
        player_feet.z + player_radius,
    );

    min.x < player_max.x
        && max.x > player_min.x
        && min.y < player_max.y
        && max.y > player_min.y
        && min.z < player_max.z
        && max.z > player_min.z
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gameplay::GameplayPlugin;
    use crate::input::actions::mask_of_name;
    use crate::static_data::voxel::DEFAULT_VOXEL_SIZE;
    use game_engine::actor::{ActorMessage, ActorOrder, ActorRuntime};
    use game_engine::voxel::{
        ChunkKey, MaxDepth, VoxOpsRead, VoxOpsWrite, VoxTree, VoxelPlugin, CHUNK_DEPTH,
    };
    use std::f32::consts::FRAC_PI_2;

    fn test_interner() -> VoxelInterner {
        VoxelInterner::new(4 * 1024 * 1024)
    }

    fn single_voxel_volume(interner: &mut VoxelInterner, point: IVec3, value: u8) -> VoxVolume {
        let mut tree = VoxTree::<u8>::new(MaxDepth::new(CHUNK_DEPTH));
        let _ = tree.set(interner.inner_mut(), point, value);
        let mut volume = VoxVolume::new(DEFAULT_VOXEL_SIZE);
        volume.insert_chunk(ChunkKey::new(0, 0, 0), tree);
        volume
    }

    #[derive(Resource, Default)]
    struct TestProducer(u64);

    fn run_fixed_update(app: &mut App) {
        let step = app.world().resource::<Time<Fixed>>().timestep();
        app.world_mut()
            .resource_mut::<Time<Fixed>>()
            .accumulate_overstep(step);
        app.update();
    }

    fn test_app(interner: VoxelInterner) -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(Time::<Fixed>::from_hz(60.0));
        app.insert_resource(SimulationTick(0));
        app.insert_resource(interner);
        let tables = crate::static_data::load_object_tables(
            &crate::static_data::ObjectTableSources::default(),
            &game_engine::modding::ObjectLayers::default(),
            1,
        )
        .expect("embedded object tables must load");
        app.insert_resource(tables);
        app.add_plugins(VoxelPlugin::default());
        app.insert_resource(BlockEditConfig {
            reach_m: 10.0,
            cooldown_ticks: 1,
            ..BlockEditConfig::default()
        });
        app.add_plugins((GameplayPlugin, BlockEditPlugin));
        app.init_resource::<TestProducer>();
        app
    }

    fn spawn_body(app: &mut App, volume: VoxVolume, transform: Transform) -> Entity {
        let global = GlobalTransform::from(transform);
        app.world_mut()
            .spawn((volume, VoxelChangeBuffer::new(), transform, global))
            .id()
    }

    fn spawn_player(app: &mut App, feet: Vec3) -> Entity {
        let entity = app
            .world_mut()
            .spawn((
                LocalPlayer,
                Transform::from_translation(feet),
                InteractionHint {
                    action: ATTACK_ACTION,
                    enabled: false,
                    target: INTERACTION_TARGET_NONE,
                },
            ))
            .id();
        let archetype = app
            .world()
            .resource::<ActorRuntime>()
            .archetype_id("player")
            .unwrap();
        crate::actor::attach_actor(app.world_mut(), entity, archetype)
            .expect("attach player actor");
        entity
    }

    fn spawn_camera(app: &mut App, transform: Transform) -> Entity {
        app.world_mut()
            .spawn((CameraFlag, transform, GlobalTransform::from(transform)))
            .id()
    }

    fn set_pressed(app: &mut App, player: Entity, pressed: u64) {
        let runtime = app.world().resource::<ActorRuntime>();
        let mut events = Vec::new();
        if pressed & BREAK_BLOCK_BIT != 0 {
            if let Some(event) = runtime.request_ability("break_block") {
                events.push(event);
            }
        }
        if pressed & PLACE_BLOCK_BIT != 0 {
            if let Some(event) = runtime.request_ability("place_block") {
                events.push(event);
            }
        }
        if events.is_empty() {
            return;
        }
        let mut seq = {
            let mut p = app.world_mut().resource_mut::<TestProducer>();
            let mut out = Vec::new();
            for event in events {
                p.0 += 1;
                out.push((p.0, event));
            }
            out
        };
        let mut msgs = app
            .world_mut()
            .resource_mut::<bevy::ecs::message::Messages<ActorMessage>>();
        for (seq, event) in seq.drain(..) {
            msgs.write(ActorMessage {
                target: player,
                order: ActorOrder {
                    producer: 0xFFFF_FFFD,
                    sequence: seq,
                },
                event,
            });
        }
    }

    fn advance_tick(app: &mut App) {
        app.world_mut().resource_mut::<SimulationTick>().0 += 1;
    }

    fn read_tree(app: &App, body: Entity, point: IVec3) -> Option<u8> {
        let volume = app.world().entity(body).get::<VoxVolume>().expect("volume");
        let interner = app.world().resource::<VoxelInterner>();
        volume
            .get_chunk(&ChunkKey::new(0, 0, 0))
            .and_then(|tree| tree.get(interner.inner(), point))
    }

    #[test]
    fn action_bits_match_the_action_table() {
        assert_eq!(mask_of_name("break_block"), Some(BREAK_BLOCK_BIT));
        assert_eq!(mask_of_name("place_block"), Some(PLACE_BLOCK_BIT));
        assert_eq!(crate::input::actions::action_of_bit(9), Some(BREAK_ACTION));
        assert_eq!(crate::input::actions::action_of_bit(8), Some(ATTACK_ACTION));
    }

    #[test]
    fn break_removes_the_target_voxel() {
        let mut interner = test_interner();
        let volume = single_voxel_volume(&mut interner, IVec3::new(5, 0, 0), GRASS_BLOCK);
        let mut app = test_app(interner);
        let body = spawn_body(&mut app, volume, Transform::IDENTITY);
        let player = spawn_player(&mut app, Vec3::ZERO);
        let camera_transform =
            Transform::from_xyz(0.1, 0.2, 0.2).with_rotation(Quat::from_rotation_y(-FRAC_PI_2));
        let _camera = spawn_camera(&mut app, camera_transform);

        set_pressed(&mut app, player, BREAK_BLOCK_BIT);
        advance_tick(&mut app);
        run_fixed_update(&mut app);

        assert_eq!(
            read_tree(&app, body, IVec3::new(5, 0, 0)),
            None,
            "break must clear the targeted voxel"
        );
    }

    #[test]
    fn place_writes_the_adjacent_face_voxel() {
        let mut interner = test_interner();
        let volume = single_voxel_volume(&mut interner, IVec3::new(5, 0, 0), GRASS_BLOCK);
        let mut app = test_app(interner);
        let body = spawn_body(&mut app, volume, Transform::IDENTITY);
        let player = spawn_player(&mut app, Vec3::ZERO);
        let _camera = spawn_camera(
            &mut app,
            Transform::from_xyz(0.1, 0.2, 0.2).with_rotation(Quat::from_rotation_y(-FRAC_PI_2)),
        );

        set_pressed(&mut app, player, PLACE_BLOCK_BIT);
        advance_tick(&mut app);
        run_fixed_update(&mut app);

        assert_eq!(
            read_tree(&app, body, IVec3::new(4, 0, 0)),
            Some(GRASS_BLOCK),
            "place must fill the voxel outside the hit face"
        );
        assert_eq!(
            read_tree(&app, body, IVec3::new(5, 0, 0)),
            Some(GRASS_BLOCK),
            "the hit voxel itself must stay solid"
        );
    }

    #[test]
    fn place_into_a_missing_chunk_is_skipped_without_pushing_an_edit() {
        let mut interner = test_interner();
        let volume = single_voxel_volume(&mut interner, IVec3::new(0, 0, 0), GRASS_BLOCK);
        let mut app = test_app(interner);
        let body = spawn_body(&mut app, volume, Transform::IDENTITY);
        let player = spawn_player(&mut app, Vec3::new(10.0, 0.0, 10.0));
        let _camera = spawn_camera(
            &mut app,
            Transform::from_xyz(-1.0, 0.2, 0.2).with_rotation(Quat::from_rotation_y(-FRAC_PI_2)),
        );

        set_pressed(&mut app, player, PLACE_BLOCK_BIT);
        advance_tick(&mut app);
        // 目标 (-1,0,0) 在 chunk (-1,0,0)，本 volume 只有 chunk 0。
        // 若错误地 push 编辑，apply_voxel_changes 的 debug_assert 会在这里失败。
        run_fixed_update(&mut app);

        let volume = app.world().entity(body).get::<VoxVolume>().expect("volume");
        assert_eq!(volume.chunk_count(), 1, "不得凭空创建 chunk");
        assert_eq!(
            read_tree(&app, body, IVec3::new(0, 0, 0)),
            Some(GRASS_BLOCK)
        );
    }

    #[test]
    fn place_is_rejected_when_it_overlaps_the_player() {
        let mut interner = test_interner();
        let volume = single_voxel_volume(&mut interner, IVec3::new(0, 0, 0), GRASS_BLOCK);
        let mut app = test_app(interner);
        // body 下移一个体素：局部 (0,0,0) 顶面正好在玩家脚底 y=0，
        // 面外一格 (0,1,0) 会占世界 y[0,0.45]，与玩家 AABB 相交。
        let body = spawn_body(
            &mut app,
            volume,
            Transform::from_xyz(0.0, -DEFAULT_VOXEL_SIZE.to_num::<f32>(), 0.0),
        );
        let player = spawn_player(&mut app, Vec3::ZERO);
        let _camera = spawn_camera(
            &mut app,
            Transform::from_xyz(0.2, 1.0, 0.2).with_rotation(Quat::from_rotation_x(-FRAC_PI_2)),
        );

        set_pressed(&mut app, player, PLACE_BLOCK_BIT);
        advance_tick(&mut app);
        run_fixed_update(&mut app);

        assert_eq!(
            read_tree(&app, body, IVec3::new(0, 1, 0)),
            None,
            "placement overlapping the player capsule must be rejected"
        );
    }

    #[test]
    fn one_tick_cannot_both_break_and_place() {
        let mut interner = test_interner();
        let volume = single_voxel_volume(&mut interner, IVec3::new(5, 0, 0), GRASS_BLOCK);
        let mut app = test_app(interner);
        let body = spawn_body(&mut app, volume, Transform::IDENTITY);
        let player = spawn_player(&mut app, Vec3::ZERO);
        let _camera = spawn_camera(
            &mut app,
            Transform::from_xyz(0.1, 0.2, 0.2).with_rotation(Quat::from_rotation_y(-FRAC_PI_2)),
        );
        set_pressed(&mut app, player, BREAK_BLOCK_BIT | PLACE_BLOCK_BIT);
        advance_tick(&mut app);
        run_fixed_update(&mut app);

        assert_eq!(read_tree(&app, body, IVec3::new(5, 0, 0)), None);
        assert_eq!(
            read_tree(&app, body, IVec3::new(4, 0, 0)),
            None,
            "break wins the tick; place must not also fire"
        );
    }

    #[test]
    fn cooldown_blocks_back_to_back_edits() {
        let mut cooldown = BlockEditCooldown::default();
        assert!(cooldown.is_ready(10, 6));
        cooldown.mark(10);
        assert!(!cooldown.is_ready(10, 6));
        assert!(!cooldown.is_ready(15, 6));
        assert!(cooldown.is_ready(16, 6));
    }

    #[test]
    fn interaction_hint_tracks_camera_target() {
        let mut interner = test_interner();
        let volume = single_voxel_volume(&mut interner, IVec3::new(5, 0, 0), GRASS_BLOCK);
        let mut app = test_app(interner);
        let _body = spawn_body(&mut app, volume, Transform::IDENTITY);
        let player = spawn_player(&mut app, Vec3::ZERO);
        let camera = spawn_camera(
            &mut app,
            Transform::from_xyz(0.1, 0.2, 0.2).with_rotation(Quat::from_rotation_y(-FRAC_PI_2)),
        );

        advance_tick(&mut app);
        run_fixed_update(&mut app);
        let hint = *app
            .world()
            .entity(player)
            .get::<InteractionHint>()
            .expect("hint must be present");
        assert_eq!(hint.target, INTERACTION_TARGET_BLOCK);
        assert!(hint.enabled);
        assert_eq!(hint.action, BREAK_ACTION);

        // 超出触及距离：方块还在，但提示必须关闭（enabled 反映 reach）。
        app.world_mut().resource_mut::<BlockEditConfig>().reach_m = 1.0;
        advance_tick(&mut app);
        run_fixed_update(&mut app);
        let hint = *app
            .world()
            .entity(player)
            .get::<InteractionHint>()
            .expect("hint must be present");
        assert_eq!(hint.target, INTERACTION_TARGET_NONE);
        assert!(!hint.enabled, "out of reach must disable the hint");
        app.world_mut().resource_mut::<BlockEditConfig>().reach_m = 10.0;

        // 抬头看天：不再命中，主按钮应回到 Attack。
        let up = Transform::from_xyz(0.1, 0.2, 0.2).with_rotation(Quat::from_rotation_x(FRAC_PI_2));
        *app.world_mut()
            .entity_mut(camera)
            .get_mut::<Transform>()
            .expect("camera transform") = up;
        *app.world_mut()
            .entity_mut(camera)
            .get_mut::<GlobalTransform>()
            .expect("camera global") = GlobalTransform::from(up);
        advance_tick(&mut app);
        run_fixed_update(&mut app);

        let hint = *app
            .world()
            .entity(player)
            .get::<InteractionHint>()
            .expect("hint must be present");
        assert_eq!(hint.target, INTERACTION_TARGET_NONE);
        assert!(!hint.enabled);
        assert_eq!(hint.action, ATTACK_ACTION);
    }

    fn voxel_target(app: &App, player: Entity) -> VoxelTarget {
        *app.world()
            .entity(player)
            .get::<VoxelTarget>()
            .expect("target published on the controlled player")
    }

    #[test]
    fn voxel_outline_and_edit_share_the_nearest_object_or_terrain_cell() {
        use crate::voxel::{IslandTag, StructureTag};
        use game_engine::math::FixedPoint;

        let mut interner = test_interner();
        let terrain_cell = IVec3::new(5, 0, 0);
        let terrain_volume = single_voxel_volume(&mut interner, terrain_cell, GRASS_BLOCK);
        let mut object_volume = single_voxel_volume(&mut interner, IVec3::X, GRASS_BLOCK);
        object_volume.voxel_size = FixedPoint::from_num(0.5);
        let mut app = test_app(interner);
        let terrain = spawn_body(&mut app, terrain_volume, Transform::IDENTITY);
        app.world_mut().entity_mut(terrain).insert(IslandTag);
        let object = spawn_body(
            &mut app,
            object_volume,
            Transform::from_xyz(1.0, 0.0, 1.1)
                .with_rotation(Quat::from_rotation_y(FRAC_PI_2))
                .with_scale(Vec3::new(1.5, 2.0, 0.5)),
        );
        app.world_mut().entity_mut(object).insert(StructureTag);
        let player = spawn_player(&mut app, Vec3::ZERO);
        spawn_camera(
            &mut app,
            Transform::from_xyz(0.1, 0.2, 0.2).with_rotation(Quat::from_rotation_y(-FRAC_PI_2)),
        );

        advance_tick(&mut app);
        run_fixed_update(&mut app);
        let target = voxel_target(&app, player);
        assert!(target.active);
        assert!(Vec3::from_array(target.origin).abs_diff_eq(Vec3::new(1.0, 0.0, 0.35), 1e-5));
        assert!(Vec3::from_array(target.edge_x).abs_diff_eq(Vec3::NEG_Z * 0.75, 1e-5));
        assert!(Vec3::from_array(target.edge_y).abs_diff_eq(Vec3::Y, 1e-5));
        assert!(Vec3::from_array(target.edge_z).abs_diff_eq(Vec3::X * 0.25, 1e-5));

        set_pressed(&mut app, player, BREAK_BLOCK_BIT);
        advance_tick(&mut app);
        run_fixed_update(&mut app);
        assert_eq!(read_tree(&app, object, IVec3::X), None);
        assert_eq!(read_tree(&app, terrain, terrain_cell), Some(GRASS_BLOCK));

        set_pressed(&mut app, player, 0);
        advance_tick(&mut app);
        run_fixed_update(&mut app);
        let target = voxel_target(&app, player);
        let size = DEFAULT_VOXEL_SIZE.to_num::<f32>();
        assert!(target.active);
        assert!(Vec3::from_array(target.origin).abs_diff_eq(terrain_cell.as_vec3() * size, 1e-5));
        assert_eq!(target.edge_x, [size, 0.0, 0.0]);

        app.world_mut().resource_mut::<BlockEditConfig>().reach_m = 1.0;
        advance_tick(&mut app);
        run_fixed_update(&mut app);
        assert_eq!(voxel_target(&app, player), VoxelTarget::default());
    }

    #[test]
    fn placement_overlap_uses_world_aabb() {
        let body = GlobalTransform::IDENTITY;
        // 体素 (0,0,0) 边长 1，玩家脚底 (0.5,0,0.5) 半径 0.35：相交。
        assert!(placement_overlaps_player(
            &body,
            IVec3::ZERO,
            1.0,
            Vec3::new(0.5, 0.0, 0.5),
            0.35,
            1.7
        ));
        // 方块在地面以下，玩家站在其顶面：不严格相交。
        assert!(!placement_overlaps_player(
            &GlobalTransform::from_xyz(0.0, -1.0, 0.0),
            IVec3::ZERO,
            1.0,
            Vec3::new(0.5, 0.0, 0.5),
            0.35,
            1.7
        ));
    }
}
