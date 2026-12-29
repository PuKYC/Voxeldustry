//! SaveNow 世界存盘接线：把「玩家 / 指令触发的全量快照」接到
//! [crate::world::save] 的采集（[capture_world]）与落盘（[write_capture]）。
//!
//! 本模块只做三件事：判断是否触发、按引擎的存档根目录构造 [SavePaths]、
//! 把结果写进 [WorldSaveStatus]。字节格式、region/meta 顺序、原子写都在
//! game_engine::save 与 [crate::world::save]，这里不重复实现、也不绕过。
//!
//! # 触发条件
//!
//! - **手动**：本 tick 读到至少一条 [SaveNow] 消息（玩家 / 指令）。
//! - **自动**：autosave_interval_ticks 到点，且本 tick 还没有存过
//!   （WorldSaveStatus::last_world_tick != Some(当前 tick)）。
//!
//! 一个 tick **最多存一次**：同 tick 同时有手动与自动时只存一次（手动优先）。
//! 手动消息在没有 SaveStore 时会被消费并记进 last_error，不会留到下个 tick
//! 悄悄重放。
//!
//! # autosave 边界语义
//!
//! tick 取 [SaveStore::tick]：由 SaveSet::Flush 在每个 FixedUpdate 先 +1，
//! 所以**第一个 tick 是 1，不是 0**。
//!
//! | 配置 | 行为 |
//! | --- | --- |
//! | None | 关闭自动存档，只响应 [SaveNow] |
//! | Some(0) / Some(1) | **每个 tick 都存**（0 与 1 等价，不会做 tick % 0） |
//! | Some(n)（n >= 2） | tick % n == 0 时存，即 n、2n、3n…… |
//!
//! # 失败
//!
//! 采集 / 写盘失败只 warn! 并写 WorldSaveStatus::last_error：**不 panic**。
//! [write_capture] 先写全部 region、最后写 world.meta，所以失败最多留下
//! 孤儿 region（下次覆盖），不会出现「meta 指向不存在的 region」。
//! 失败时 saves / last_world_tick 都不前进。
//!
//! # 落盘屏障
//!
//! 合并写前先 [SaveStore::quiesce]：把流式层攒下的脏块全部交给后台，并等在途
//! 写结束。这样 SaveNow 与后台 region 写不会交叉——否则后台那条「读旧
//! region -> 整文件覆盖」的写可能在 SaveNow 之后落地，用旧内容盖掉刚写的
//! 快照；[write_capture] 的合并写也只有在没有并发写时才可靠。屏障失败直接
//! 记 last_error 并放弃本次存档，不写 meta / region。没有后台线程的 store
//!（离线测试替身）跳过屏障：它永远不会写盘，磁盘就是权威。
//!
//! # 无触发零 IO
//!
//! 没有触发时只读资源（tick / 状态），不建目录、不碰文件、不 stat 路径。
//!
//! # 装配
//! ```ignore
//! # use bevy::prelude::*;
//! # use game_core::world::save_plugin::{SavePlugin, SaveConfig, WorldSavePlugin, WorldSaveConfig};
//! # let mut app = App::new();
//! # let root = std::path::PathBuf::from("/tmp/save");
//! app.add_plugins(SavePlugin { config: SaveConfig { root: root.clone(), ..Default::default() } });
//! app.add_plugins(WorldSavePlugin {
//!     config: WorldSaveConfig { autosave_interval_ticks: Some(600) },
//! });
//! ```
//!
//! WorldSavePlugin 依赖 SaveConfig / SaveStore（game-engine 的 SavePlugin 注册）
//! 与采集所需的 PersistRegistry / OpaqueComponents / IslandRegistry / WorldSeed /
//! VoxelInterner / StableIdAllocator / StableEntityIndex。
//! 建议先装引擎的 SavePlugin 再装本插件：这样 WorldSavePlugin::build 就能拿到
//! 配置好的根目录；即使顺序反了，系统第一次真正存档前也会按 SaveConfig::root
//! 重建 [WorldSavePaths]（只在根目录变化时重建，不丢本会话的 .recovered 状态）。

use std::path::PathBuf;

use bevy::ecs::message::MessageCursor;
use bevy::prelude::*;

use game_engine::backend::BackendShutdown;
use game_engine::residency::GameTickSet;
use game_engine::save::{SaveConfig, SaveError, SaveErrorKind, SavePaths, SaveSet, SaveStore};

use crate::input::ReadOnlySession;
use crate::voxel::stream::VoxelStreamConfig;
use crate::world::save::{capture_world, write_capture, SaveBlocked, SlotRevision, WorldCapture};

/// SaveNow 前落盘屏障的超时：正常 flush 是亚毫秒级，5s 已经意味着磁盘或后台
/// 线程异常；宁可本次存档失败并报错，也不要把主线程无限卡在存档上。
const QUIESCE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// 装配方显式给出的世界存档根目录。
///
/// 存档根目录属于「部署 / 会话选择」，不是世界状态，所以不塞进
/// [WorldSaveConfig]（后者是世界语义配置）。[StreamingWorldPlugin] 只在**看到
/// 本资源**时才装 [SavePlugin] / [WorldSavePlugin]；没有它就保持 `ChunkPersistence`
/// 的默认 `NoStore`——流式层照常装卸，只是不落盘（headless / 单测）。
///
/// [StreamingWorldPlugin]: crate::world::StreamingWorldPlugin
#[derive(Resource, Debug, Clone)]
pub struct SaveRoot(pub PathBuf);

/// 世界存盘配置（由装配方插入，也可作为 [WorldSavePlugin] 的构造参数）。
///
/// 生成器版本**不在这里**：它只有一个来源
/// [VoxelStreamConfig::generator_version]。存档插件与流式卸载落盘共用同一个值，
/// 磁盘上同一个块才不会出现两个互相矛盾的版本号。
#[derive(Resource, Clone, Debug, Default, PartialEq, Eq)]
pub struct WorldSaveConfig {
    /// 自动存档周期（tick）；None = 关闭。Some(0) / Some(1) = 每个 tick。
    ///
    /// tick 来自 [SaveStore::tick]（每个 FixedUpdate +1，首 tick 为 1），
    /// 即 Some(n) 在 n、2n、3n…… 落盘。
    pub autosave_interval_ticks: Option<u64>,
}

/// 玩家 / 指令触发的**全量世界快照**请求。
///
/// 每条消息最多触发一次存档；同一 tick 的多条消息合并成一次。
#[derive(Message, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SaveNow;

/// 世界存盘的运行期状态（只由本插件写）。
#[derive(Resource, Debug, Default, PartialEq, Eq)]
pub struct WorldSaveStatus {
    /// 成功落盘的次数。
    pub saves: u64,
    /// 最近一次**成功**落盘时 SaveStore::tick() 的值。
    pub last_world_tick: Option<u64>,
    /// 最近一次失败的原因；成功后清空。
    pub last_error: Option<String>,
}

/// 孤儿 region 的处理策略，读档成功后生效。
///
/// 「孤儿」= 磁盘上有 `<root>/<id>/` 目录，但 `world.meta.bodies` 里没有这个
/// body：崩溃中断、`WipeWorld`、换存档、手工拷档都会留下它们。它们不影响读档
/// 正确性（`LoadStats::orphan_regions` 只计数），但会让存档树越积越大。
///
/// 默认是 [OrphanPolicy::Keep]：删除玩家数据不可逆，必须由装配方显式选择。
/// 选 [OrphanPolicy::Delete] 时，读档**成功之后**立刻回收：目录里的 region 文件
/// 连同 `.tmp` / `.corrupt` / `.recovered` 一起删，随后删掉空目录。
/// 读档失败不回收——宁可留垃圾，也不要在一份读不动的存档上做破坏性操作。
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OrphanPolicy {
    /// 只统计，不动磁盘（默认）。
    #[default]
    Keep,
    /// 读档成功后删除 meta 里没有的 body 目录。
    Delete,
}

/// 本插件自己持有的 [SavePaths]（SavePaths 不是 Clone，不从 SaveStore 取）。
///
/// 以 SaveConfig::root 构造；SaveConfig 在 build 时还没出现（装配顺序反了）
/// 就用 SaveConfig::default().root 兜底，系统第一次存档前按真实根目录重建。
#[derive(Resource, Debug)]
pub struct WorldSavePaths(pub SavePaths);

/// ActorRuntime 只允许在 FixedUpdate 调度退出后采集。
#[derive(Resource, Default)]
struct PendingRuleSave {
    retries: u8,
}

const MAX_RULE_SAVE_RETRIES: u8 = 3;

/// ActorRuntime 在 Last 收件且没有公开的收件集合；独立调度保证顺序。
#[derive(bevy::ecs::schedule::ScheduleLabel, Debug, Clone, Copy, Hash, PartialEq, Eq)]
struct AfterActorInbox;

impl WorldSavePaths {
    /// 底层路径对象。
    #[must_use]
    pub fn paths(&self) -> &SavePaths {
        &self.0
    }
}

/// 世界存盘插件：插配置 / 状态 / 路径，注册 [SaveNow] 与 exclusive 存档系统。
#[derive(Clone, Debug, Default)]
pub struct WorldSavePlugin {
    /// 插件配置（同时作为 [WorldSaveConfig] 资源插入）。
    pub config: WorldSaveConfig,
}

impl Plugin for WorldSavePlugin {
    fn build(&self, app: &mut App) {
        let configured_root = app
            .world()
            .get_resource::<SaveConfig>()
            .map(|config| config.root.clone());
        if configured_root.is_none() {
            warn!(
                "WorldSavePlugin：装配时还没有 SaveConfig（建议先 add_plugins(SavePlugin)）；\
                 暂用默认根目录 {:?}，第一次存档前会按 SaveConfig 重建",
                SaveConfig::default().root
            );
        }
        let root = configured_root.unwrap_or_else(|| SaveConfig::default().root);
        // 只读会话以资源为准（存档层的 SaveConfig 可能还没插进来）；两者任意一个
        // 说只读，路径对象就必须是只读的，否则刷新路径时会把闸门悄悄拆掉。
        let read_only = app.world().contains_resource::<ReadOnlySession>()
            || app
                .world()
                .get_resource::<SaveConfig>()
                .is_some_and(|config| config.read_only);

        app.insert_resource(self.config.clone())
            .init_resource::<WorldSaveStatus>()
            // 装配方可以用 insert_resource(OrphanPolicy::Delete) 覆盖；这里 init
            // 一次保证读档引导读得到默认值（Keep）。
            .init_resource::<OrphanPolicy>()
            .insert_resource(WorldSavePaths(if read_only {
                SavePaths::read_only(root)
            } else {
                SavePaths::new(root)
            }))
            .add_message::<SaveNow>()
            .configure_sets(
                FixedUpdate,
                SaveSet::Flush.run_if(not(resource_exists::<SaveBlocked>)),
            )
            .add_systems(
                FixedUpdate,
                guard_pending_writes
                    .before(SaveSet::Flush)
                    .in_set(GameTickSet::Save),
            )
            .configure_sets(
                FixedUpdate,
                crate::gameplay::GameplaySet::Cleanup.before(GameTickSet::Save),
            )
            // 排在 SaveSet::Poll 之后：先让 Flush 推进 tick、Poll 回收后台结果，
            // 再拿世界做全量采集，避免和存档层的世界访问抢在同一段。
            .add_systems(
                FixedUpdate,
                save_now_system
                    .in_set(GameTickSet::Save)
                    .after(SaveSet::Poll),
            );

        // 退出存档与 FixedUpdate 无关：runner 退出前只补跑一帧 update，
        // FixedUpdate 可能一步都不走，所以必须挂在每帧必跑的 Last 上。
        app.add_systems(FixedLast, save_rules_at_boundary)
            .add_systems(AfterActorInbox, save_on_shutdown);
        app.world_mut()
            .resource_mut::<bevy::app::MainScheduleOrder>()
            .insert_after(Last, AfterActorInbox);
    }
}

/// 触发判定：autosave 是否到点（不做 IO）。
fn autosave_due(config: &WorldSaveConfig, tick: u64) -> bool {
    match config.autosave_interval_ticks {
        None => false,
        // 0 与 1 同义：每个 tick；别让 tick % 0 变成 panic。
        Some(interval) if interval <= 1 => true,
        Some(interval) => tick.is_multiple_of(interval),
    }
}

/// 只在确有待写块时读盘。引擎 Flush 早于手动/自动存档，不可等 perform_save 才拒绝。
fn guard_pending_writes(world: &mut World) {
    if world.contains_resource::<SaveBlocked>() {
        return;
    }
    let Some(store) = world.get_resource::<SaveStore>() else {
        return;
    };
    if !store.config().read_only {
        if let Err(error) = super::save::check_legacy_save_host(world) {
            world.insert_resource(SaveBlocked);
            record_error(world, error.to_string());
            return;
        }
    }
    if !store.config().read_only
        && world
            .get_resource::<crate::rules::RuleFault>()
            .is_some_and(|fault| fault.0.is_some())
    {
        if let Err(error) = super::save::check_save_session(world) {
            world.insert_resource(SaveBlocked);
            record_error(world, error.to_string());
        }
        return;
    }
    if store.config().read_only || store.dirty_count() == 0 {
        return;
    }
    if world.contains_resource::<ReadOnlySession>()
        || world
            .get_resource::<SaveConfig>()
            .is_some_and(|c| c.read_only || c.root != store.config().root)
    {
        world.insert_resource(SaveBlocked);
        record_error(world, "只读会话或存档根目录不一致，已阻止后台写入");
        return;
    }
    let paths = SavePaths::new(store.config().root.clone());
    let rules = world.contains_resource::<crate::rules::RuleSaveSession>();
    let expected = world
        .get_resource::<SlotRevision>()
        .copied()
        .or_else(|| rules.then(SlotRevision::default));
    if let Err(error) = super::save::check_save_session(world)
        .and_then(|_| super::save::read_target(&paths, expected, rules))
    {
        world.insert_resource(SaveBlocked);
        record_error(world, error.to_string());
    }
}

/// 让 [WorldSavePaths] 跟上 SaveConfig::root。
///
/// 只在根目录变化（或资源被移除）时重建；正常情况下零分配、零 IO。重建会丢掉
/// [SavePaths] 本会话的 .recovered / quarantine 粘性状态，所以只在装配顺序
/// 导致根目录不一致时发生。
fn refresh_paths(world: &mut World) {
    let configured = world
        .get_resource::<SaveConfig>()
        .map(|config| config.root.clone());
    let root = match configured {
        Some(root) => root,
        None => world.get_resource::<WorldSavePaths>().map_or_else(
            || SaveConfig::default().root,
            |paths| paths.0.root().to_path_buf(),
        ),
    };
    let read_only = world.contains_resource::<ReadOnlySession>()
        || world
            .get_resource::<WorldSavePaths>()
            .is_some_and(|paths| paths.0.is_read_only());
    let stale = world.get_resource::<WorldSavePaths>().is_none_or(|paths| {
        paths.0.root() != root.as_path() || paths.0.is_read_only() != read_only
    });
    if stale {
        world.insert_resource(WorldSavePaths(if read_only {
            SavePaths::read_only(root)
        } else {
            SavePaths::new(root)
        }));
    }
}

/// exclusive 存档系统：&mut World 才能跑 [capture_world]。
///
/// 采集前先做 [SaveStore::quiesce] 屏障：它保证 SaveNow 与后台 region 写不
/// 交叉，[write_capture] 的合并写（保留已卸载块）才不会被在途的旧内容覆盖。
fn save_now_system(world: &mut World, mut cursor: Local<MessageCursor<SaveNow>>) {
    // 先消费消息：无论后面成功与否，本 tick 的请求都只算一次。
    let requested = {
        let messages = world.resource::<Messages<SaveNow>>();
        cursor.read(messages).count() > 0
    };

    let Some(tick) = world.get_resource::<SaveStore>().map(SaveStore::tick) else {
        if requested {
            record_error(
                world,
                "缺少 SaveStore 资源（game-engine 的 SavePlugin 未装配）",
            );
        }
        return;
    };

    let config = world.resource::<WorldSaveConfig>().clone();
    let last_saved_tick = world
        .get_resource::<WorldSaveStatus>()
        .and_then(|status| status.last_world_tick);
    let autosave_now = autosave_due(&config, tick) && last_saved_tick != Some(tick);
    if !requested && !autosave_now {
        return;
    }

    if world.contains_resource::<crate::rules::RuleSaveSession>() {
        world.init_resource::<PendingRuleSave>();
    } else {
        perform_save(world, tick);
    }
}

fn save_rules_at_boundary(world: &mut World) {
    if let Some(request) = world.remove_resource::<PendingRuleSave>() {
        let tick = world.resource::<SaveStore>().tick();
        try_save(world, tick, Some(request.retries));
    }
}

fn retry_rule_save(world: &mut World, retries: Option<u8>, reason: impl std::fmt::Display) {
    match retries {
        Some(count) if count < MAX_RULE_SAVE_RETRIES => {
            let retries = count + 1;
            world.insert_resource(PendingRuleSave { retries });
            record_error(
                world,
                format!("{reason}；下一固定步重试 {retries}/{MAX_RULE_SAVE_RETRIES}"),
            );
        }
        Some(_) => record_error(world, format!("{reason}；已达到存档重试上限")),
        None => record_error(world, reason.to_string()),
    }
}

/// 真正执行一次全量存档（调用方已经把门控 / tick 判完）。
///
/// 屏障前检查目标与身份，屏障成功后才 [write_capture] 落盘并记账。失败只记
/// [WorldSaveStatus::last_error]，不 panic、不前进 saves / last_world_tick。
pub(super) fn perform_save(world: &mut World, tick: u64) {
    try_save(world, tick, None);
}

fn try_save(world: &mut World, tick: u64, retries: Option<u8>) {
    // 只读会话：连采集都不做。SavePaths 已经在 store 层拒绝写入，这里提前
    // 返回只是省掉一次全量采集与后台任务，并给出一条明确日志。
    if world.contains_resource::<ReadOnlySession>()
        || world
            .get_resource::<SaveStore>()
            .is_some_and(|s| s.config().read_only)
        || world
            .get_resource::<SaveConfig>()
            .is_some_and(|config| config.read_only)
    {
        warn!("只读会话不写存档：本次存档请求不写盘");
        return;
    }
    if let Err(error) = super::save::check_save_session(world) {
        world.insert_resource(SaveBlocked);
        record_error(world, error.to_string());
        return;
    }
    // 读档被拒绝（SaveBlocked）时世界只是空壳：此刻任何落盘都会把原档覆盖成
    // 一个空世界，而原档本身是好的，玩家装回 mod / 插件后还想再进。所有触发
    // 路径（手动 SaveNow、自动存档、退出补跑帧）都汇到 perform_save，一个闸门
    // 就够。warn 每次真正触发的请求一条（触发点在 tick / 消息判定之后），既不会
    // 每帧刷屏，也不会让「按了保存却没反应」静默。
    if world.contains_resource::<SaveBlocked>() {
        warn!("世界存档已禁用（读档被拒绝，原档保留）：本次存档请求不写盘");
        return;
    }

    // 生成器版本只认流式层配置：卸载落盘（voxel::stream）也读同一个资源，
    // 两条写路径才不会给同一块写出两个版本号。缺配置时**不能**用默认值兜底：
    // 写错版本号会让下次读档把旧地形当成新地形，比不写更糟。
    let generator_version = world
        .get_resource::<VoxelStreamConfig>()
        .map(|config| config.generator_version);
    let Some(generator_version) = generator_version else {
        record_error(world, "世界存档缺少 VoxelStreamConfig：无法确定生成器版本");
        return;
    };

    refresh_paths(world);
    if world
        .get_resource::<SaveStore>()
        .is_some_and(|s| s.config().root != world.resource::<WorldSavePaths>().paths().root())
    {
        world.insert_resource(SaveBlocked);
        record_error(world, "存档路径与后台写入目录不一致");
        return;
    }

    // v3 先确认规则、Actor 和定义都可保存，避免错误会话触发后台写屏障。
    let prepared = match capture_world(world, tick, generator_version).and_then(|capture| {
        super::save::check_target(world.resource::<WorldSavePaths>().paths(), &capture)?;
        let revision = SlotRevision::of(&capture.meta, capture.frozen.as_ref())?;
        Ok((capture, revision))
    }) {
        Ok(value) => value,
        Err(error) => {
            // 规则检查点接口将上游错误转为文本；只在失败路径复核类型，
            // 不解析错误字符串，也不消费或清空消息。
            if matches!(
                game_engine::actor::WorldParts::capture(world),
                Err(game_engine::actor::CaptureError::PendingExternalMessages)
            ) || matches!(error.kind(), game_engine::save::SaveErrorKind::Io { .. })
            {
                retry_rule_save(world, retries, format!("采集失败：{error}"));
                return;
            }
            if world.contains_resource::<crate::rules::RuleSaveSession>()
                || world.contains_resource::<SlotRevision>()
            {
                world.insert_resource(SaveBlocked);
            }
            record_error(world, format!("采集失败：{error}"));
            return;
        }
    };

    // 落盘屏障：先让流式层把脏块交给后台并等在途写结束，否则后台那条
    //「读旧 region -> 整文件覆盖」可能在下面的 write_capture 之后落地。
    let quiesce_failure = match world.get_resource::<SaveStore>() {
        // 上面已经确认 SaveStore 存在；这里只是拿不到借用时不 panic。
        None => None,
        Some(store) if !store.has_worker() && prepared.0.frozen.is_none() => {
            // 离线 store（测试替身）不会写盘，磁盘就是权威，屏障无意义。
            None
        }
        Some(store) => match store.quiesce(QUIESCE_TIMEOUT) {
            Ok(()) => {
                let dirty = store.dirty_count();
                if dirty > 0 && prepared.0.frozen.is_some() {
                    retry_rule_save(world, retries, "卸载块尚未提交，保留上次规则存档");
                    return;
                }
                if dirty > 0
                    && world
                        .get_resource::<crate::voxel::stream::PendingUnloads>()
                        .is_some_and(|pending| {
                            pending.0.iter().any(|(&(body, key), entry)| {
                                entry
                                    .version
                                    .is_some_and(|v| !store.is_committed(body, key, v))
                            })
                        })
                {
                    record_error(world, "卸载块尚未提交，保留旧存档并等待重试");
                    return;
                }
                if dirty > 0 {
                    warn!(
                        "世界存档：屏障完成，但仍有 {dirty} 个块未落盘（写失败？）；本次快照照常写入，残留块交给 Flush 重试"
                    );
                }
                None
            }
            Err(error) => Some(error),
        },
    };
    if let Some(error) = quiesce_failure {
        // 屏障失败时后台可能还有写会落地：不能采集 / 写 meta，否则合并写
        // 的前提（没有并发 region 写）不成立，可能再次丢块。
        retry_rule_save(world, retries, format!("落盘屏障失败：{error}"));
        return;
    }

    let expected_step = world
        .get_resource::<bevy::time::Time<bevy::time::Fixed>>()
        .map(|time| time.timestep());
    let (capture, revision) = prepared;
    let written = {
        let paths = world.resource::<WorldSavePaths>();
        if world.get_resource::<crate::bevy_backend::WorldSlotMode>()
            == Some(&crate::bevy_backend::WorldSlotMode::Create)
            && world.resource::<WorldSaveStatus>().saves == 0
        {
            publish_initial_slot(&paths.0, &capture, expected_step, |stage| {
                write_capture(stage, &capture)
            })
        } else {
            write_capture(&paths.0, &capture)
        }
    };
    match written {
        Ok(()) => {
            world.insert_resource(revision);
            let mut owned = world.resource_mut::<super::save::EntityChunks>();
            owned.0.retain(|pair| !capture.deletions.contains(pair));
            record_success(world, tick);
        }
        Err(error) => {
            if error.path() == "world.rules" {
                world.insert_resource(SaveBlocked);
                record_error(world, format!("写盘失败：{error}"));
            } else {
                retry_rule_save(world, retries, format!("写盘失败：{error}"));
            }
        }
    }
}

/// Create 初次快照：写入 sibling 临时槽 -> 正式只读路径校验 -> rename 发布。
///
/// 全部 region 与 meta 成功写完并通过 `validate_captured_slot` 之后才 rename
/// 到最终 root；校验前最终槽目录里没有任何文件。失败只递归清理本次暂存目录，
/// 并清掉仍为空的 Create 占位目录（非空已有槽保持原状，绝不覆盖/触碰）。
fn publish_initial_slot(
    paths: &SavePaths,
    capture: &WorldCapture,
    expected_step: Option<std::time::Duration>,
    write: impl FnOnce(&SavePaths) -> Result<(), SaveError>,
) -> Result<(), SaveError> {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = paths.root();
    let io = |error: std::io::Error| {
        SaveError::semantic(
            root.display().to_string(),
            SaveErrorKind::Io {
                stage: "publish initial slot",
                kind: error.kind(),
                raw: error.raw_os_error(),
            },
        )
    };
    let cleanup_empty_root = || {
        if root.is_dir() {
            match fs::remove_dir(root) {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(error) => warn!("清理初始存档空槽失败 {}：{error}", root.display()),
            }
        }
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |delta| delta.as_nanos());
    let stage = root.with_file_name(format!(
        ".creating-{}-{}-{}",
        std::process::id(),
        nanos,
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(error) = fs::create_dir(&stage) {
        cleanup_empty_root();
        return Err(io(error));
    }
    let result = (|| {
        let stage_paths = SavePaths::new(&stage);
        write(&stage_paths)?;
        super::save::validate_captured_slot(&stage_paths, capture, expected_step)?;
        // 只移除空的 Create 占位目录；非空目录/已有槽让 remove_dir 直接失败，
        // 保持原状并把错误交给调用方。Windows 不支持目录覆盖目录。
        if root.try_exists().map_err(io)? {
            fs::remove_dir(root).map_err(io)?;
        }
        fs::rename(&stage, root).map_err(io)
    })();
    if result.is_err() {
        if let Err(error) = fs::remove_dir_all(&stage) {
            warn!("清理初始存档暂存目录失败 {}：{error}", stage.display());
        }
        cleanup_empty_root();
    }
    result
}

/// exclusive 退出存档系统：消费 [BackendShutdown] 并做一次全量快照。
///
/// # 为什么放在 `Last` 后
///
/// runner 收到 Shutdown 后只保证再跑**一帧** `App::update()`；`FixedUpdate`
/// 依赖累计时间，这一帧可能一步都不走。等 Actor 收件完成再采集，不推进模拟。
///
/// # 为什么用 `remove_resource`
///
/// 标记必须是一次性的：读走但不移除，会让同一帧后续的 `Last` 系统或之后
/// 任何一次 `update()` 重复存档。移除即消费，不需要额外清理路径。
///
/// # 代价
///
/// 退出保存必然是一次**全量快照**，且包含 [SaveStore::quiesce] 屏障：主线程
/// 会阻塞到在途 region 写结束（最长 [QUIESCE_TIMEOUT]），与 SaveNow 相同。
pub fn save_on_shutdown(world: &mut World) {
    if world.remove_resource::<BackendShutdown>().is_none() {
        return;
    }
    world.remove_resource::<PendingRuleSave>();
    let Some(tick) = world.get_resource::<SaveStore>().map(SaveStore::tick) else {
        record_error(
            world,
            "缺少 SaveStore 资源（game-engine 的 SavePlugin 未装配）",
        );
        return;
    };
    perform_save(world, tick);
}

fn record_success(world: &mut World, tick: u64) {
    if let Some(mut status) = world.get_resource_mut::<WorldSaveStatus>() {
        status.saves += 1;
        status.last_world_tick = Some(tick);
        status.last_error = None;
    }
}

fn record_error(world: &mut World, reason: impl Into<String>) {
    let reason = reason.into();
    warn!("世界存档失败：{reason}");
    if let Some(mut status) = world.get_resource_mut::<WorldSaveStatus>() {
        status.last_error = Some(reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use game_engine::backend::BackendShutdown;
    use game_engine::body_key::BodyKey;
    use game_engine::identity::{
        StableEntityId, StableEntityIndex, StableIdAllocator, StableIdPlugin,
    };
    use game_engine::math::{FixedPoint, Vec3F};
    use game_engine::residency::ChunkAnchor;
    use game_engine::save::{
        read_region, read_world_meta, region_of, ChunkRecord, OpaqueComponents, Persist,
        PersistPlugin, PersistRegistry, SavePlugin,
    };
    use game_engine::voxel::{
        ChunkKey, MaxDepth, VoxOpsBulkWrite, VoxTree, VoxVolume, VoxelBox, VoxelDirtySet,
        VoxelInterner, CHUNK_DEPTH,
    };

    use crate::static_data::voxel::BiomeId;
    use crate::voxel::body::spawn_island_entity;
    use crate::voxel::stream::VoxelStreamConfig;
    use crate::voxel::GameVoxelPlugin;
    use crate::world::{load_world, IslandRegistry, WorldPlugin, WorldSeed};

    /// 与 [VoxelStreamConfig] 的默认版本一致；SaveNow 只认这个资源。
    const GENERATOR_VERSION: u32 = 1;

    /// std::env::temp_dir 下的唯一子目录；Drop 时整棵删掉（与 world::save 测试一致）。
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("系统时钟早于 UNIX_EPOCH")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "ecs_game_save_plugin_{tag}_{}_{nanos}_{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed),
            ));
            std::fs::create_dir_all(&path).expect("创建临时目录");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// 真插件装配（不 mock）：采集 / 读档需要的资源都由插件注册。
    fn test_app(root: &Path, autosave: Option<u64>) -> App {
        build_app(root, autosave, None)
    }

    fn build_app(
        root: &Path,
        autosave: Option<u64>,
        session: Option<crate::rules::RuleSaveSession>,
    ) -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(StableIdPlugin);
        app.add_plugins(PersistPlugin);
        app.add_plugins(WorldPlugin);
        app.add_plugins(GameVoxelPlugin);
        if let Some(session) = session {
            use crate::rules::{PreparedRules, RuleCheckpoint};
            let rules = if let Some(data) = &session.0 {
                let (rules, step) = RuleCheckpoint::prepare_frozen(data).unwrap();
                app.insert_resource(Time::<Fixed>::from_duration(step));
                rules
            } else {
                PreparedRules::builtin(true).unwrap()
            };
            app.insert_resource(rules)
                .insert_resource(session)
                .add_plugins((
                    crate::gameplay::GameplayPlugin,
                    crate::gameplay::DeathPlugin,
                ));
        }
        // SaveNow 的生成器版本只从流式层配置读；测试里显式给出，缺配置的用例
        // 自己 remove_resource。
        app.init_resource::<VoxelStreamConfig>();
        // 先装引擎存档插件：WorldSavePlugin::build 才能拿到 root。
        app.add_plugins(SavePlugin {
            config: SaveConfig {
                root: root.to_path_buf(),
                ..SaveConfig::default()
            },
        });
        app.add_plugins(WorldSavePlugin {
            config: WorldSaveConfig {
                autosave_interval_ticks: autosave,
            },
        });
        app.finish();
        app.cleanup();
        app
    }

    /// 手工装配一个只有资源的空世界（读档 / 回读用）。
    fn bare_world(seed: u64) -> World {
        let mut world = World::new();
        world.insert_resource(WorldSeed(seed));
        world.insert_resource(IslandRegistry::new());
        world.insert_resource(StableIdAllocator::default());
        world.insert_resource(StableEntityIndex::default());
        world.insert_resource(VoxelInterner::new(4 * 1024 * 1024));
        world.insert_resource(PersistRegistry::new());
        world.insert_resource(OpaqueComponents::default());
        world
    }

    /// 跑一个 FixedUpdate（等同于一个存档 tick）；SaveSet::Flush 会先推进 tick。
    fn tick(app: &mut App) {
        app.world_mut().run_schedule(FixedUpdate);
        app.world_mut().run_schedule(FixedPostUpdate);
        app.world_mut().run_schedule(FixedLast);
    }

    fn insert_filled_chunk(world: &mut World, volume: &mut VoxVolume, key: ChunkKey, value: u8) {
        let mut tree = VoxTree::<u8>::new(MaxDepth::new(CHUNK_DEPTH));
        {
            let mut interner = world.resource_mut::<VoxelInterner>();
            tree.fill(interner.inner_mut(), value);
        }
        volume.insert_chunk(key, tree);
    }

    /// 造一个带一个实心块的岛，返回 (body 键, 块键)。
    fn spawn_island_with_chunk(world: &mut World) -> (BodyKey, ChunkKey) {
        let (entity, island_id) = spawn_island_entity(world, Vec3F::ZERO, true, BiomeId(1));
        let chunk = ChunkKey::new(2, 0, 0);
        let mut volume = VoxVolume::new(FixedPoint::from_num(1));
        insert_filled_chunk(world, &mut volume, chunk, 1);
        world.entity_mut(entity).insert(volume);
        let body = BodyKey::from(island_id);
        // 夹具直接往 volume 塞块，绕过了 set_voxel_for；这里补标编辑，
        // 让 capture 把它当作玩家改过的内容（否则按新语义只写入墓碑）。
        world
            .resource_mut::<VoxelDirtySet>()
            .mark_edited_for(Some(body), chunk, VoxelBox::FULL);
        (body, chunk)
    }

    fn frozen_section_bytes(
        frozen: &game_engine::save::FrozenWorld,
    ) -> Vec<(String, u16, Vec<u8>)> {
        frozen
            .sections
            .iter()
            .map(|section| (section.id.clone(), section.schema, section.payload.clone()))
            .collect()
    }

    fn section_bytes<'a>(sections: &'a [(String, u16, Vec<u8>)], id: &str) -> &'a [u8] {
        sections
            .iter()
            .find(|entry| entry.0.as_str() == id)
            .map_or(&[][..], |entry| entry.2.as_slice())
    }

    fn save_tree(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
            for entry in fs::read_dir(dir).expect("读存档目录") {
                let path = entry.expect("读目录项").path();
                if path.is_dir() {
                    walk(root, &path, out);
                } else {
                    let relative = path.strip_prefix(root).expect("在存档根下").to_path_buf();
                    out.push((relative, fs::read(&path).expect("读文件")));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    #[test]
    fn initial_v3_failure_discards_stage_and_retry_preserves_frozen_sections() {
        use crate::bevy_backend::WorldSlotMode;
        use crate::rules::RuleSaveSession;
        use game_engine::save::read_world_meta_with_frozen;

        let parent = TempDir::new("v3_publish");
        let root = parent.path().join("slot");
        let paths = SavePaths::new(&root);
        let mut app = build_app(&root, Some(2), Some(RuleSaveSession(None)));
        app.insert_resource(WorldSlotMode::Create)
            .insert_resource(SaveRoot(root.clone()));
        let (body, key) = spawn_island_with_chunk(app.world_mut());
        let capture = capture_world(app.world_mut(), 0, GENERATOR_VERSION).unwrap();
        let expected_frozen = capture.frozen.as_ref().expect("规则世界必须冻结").clone();
        assert_eq!(
            expected_frozen
                .sections
                .iter()
                .map(|section| section.id.as_str())
                .collect::<Vec<_>>(),
            [
                "core:actors",
                "core:config",
                "core:deaths",
                "core:diagnostics",
                "core:identity",
                "core:program",
                "core:rules",
                "core:schedule",
                "core:subjects",
            ]
        );
        let error = publish_initial_slot(&paths, &capture, None, |stage| {
            let mut tmp = stage.world_meta().into_os_string();
            tmp.push(".tmp");
            fs::create_dir(PathBuf::from(tmp)).unwrap();
            write_capture(stage, &capture)
        })
        .unwrap_err();
        assert_eq!(error.kind().code(), "save.io");
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 0);
        assert!(!root.exists(), "发布失败不能留下最终槽或空槽");

        fs::create_dir(&root).unwrap();
        super::super::streaming::persist_new_slot(app.world_mut());
        assert_eq!(app.world().resource::<WorldSaveStatus>().saves, 1);
        assert!(paths.region(body, key).exists());
        let read = || {
            let (meta, frozen) = read_world_meta_with_frozen(&paths).unwrap().unwrap();
            let frozen = frozen.expect("v3 档必须带冻结段");
            (
                meta.world_tick,
                frozen.definition_version,
                frozen.definition_fingerprint,
                frozen_section_bytes(&frozen),
            )
        };
        let initial = read();
        assert_eq!(initial.0, 0);
        assert_eq!(initial.1, expected_frozen.definition_version);
        assert_eq!(initial.2, expected_frozen.definition_fingerprint);
        assert_eq!(initial.3, frozen_section_bytes(&expected_frozen));
        tick(&mut app);
        tick(&mut app);
        let auto = read();
        assert_eq!(auto.0, 2);
        assert_eq!(auto.1, initial.1);
        assert_eq!(auto.2, initial.2, "定义指纹在后续保存中保持不变");
        assert_eq!(
            section_bytes(&auto.3, "core:program"),
            section_bytes(&initial.3, "core:program")
        );
        assert_eq!(
            section_bytes(&auto.3, "core:schedule"),
            section_bytes(&initial.3, "core:schedule")
        );
        assert_ne!(
            section_bytes(&auto.3, "core:config"),
            section_bytes(&initial.3, "core:config")
        );
        tick(&mut app);
        app.insert_resource(BackendShutdown);
        save_on_shutdown(app.world_mut());
        let exit = read();
        assert_eq!(exit.0, 3);
        assert_eq!(exit.2, initial.2, "退出保存也保持定义指纹不变");
        assert_eq!(
            section_bytes(&exit.3, "core:program"),
            section_bytes(&initial.3, "core:program")
        );
        assert_eq!(
            section_bytes(&exit.3, "core:schedule"),
            section_bytes(&initial.3, "core:schedule")
        );
        assert_ne!(
            section_bytes(&exit.3, "core:config"),
            section_bytes(&auto.3, "core:config")
        );
    }

    #[test]
    fn initial_stage_corruption_rejects_publish() {
        use crate::bevy_backend::WorldSlotMode;
        use crate::rules::RuleSaveSession;

        for corruption in ["truncate_meta", "truncate_region", "flip_meta_digest"] {
            let parent = TempDir::new("v3_readback");
            let root = parent.path().join("slot");
            let paths = SavePaths::new(&root);
            let mut app = build_app(&root, None, Some(RuleSaveSession(None)));
            app.insert_resource(WorldSlotMode::Create)
                .insert_resource(SaveRoot(root.clone()));
            let (body, key) = spawn_island_with_chunk(app.world_mut());
            let capture = capture_world(app.world_mut(), 0, GENERATOR_VERSION).unwrap();
            let error = publish_initial_slot(&paths, &capture, None, |stage| {
                write_capture(stage, &capture)?;
                match corruption {
                    "truncate_meta" => {
                        let meta_path = stage.world_meta();
                        let mut bytes = fs::read(&meta_path).unwrap();
                        bytes.truncate(10);
                        fs::write(&meta_path, bytes).unwrap();
                    }
                    "truncate_region" => {
                        let region_path = stage.region(body, key);
                        let mut bytes = fs::read(&region_path).unwrap();
                        bytes.truncate(8);
                        fs::write(&region_path, bytes).unwrap();
                    }
                    "flip_meta_digest" => {
                        let meta_path = stage.world_meta();
                        let mut bytes = fs::read(&meta_path).unwrap();
                        let last = bytes.len() - 1;
                        bytes[last] ^= 0xff;
                        fs::write(&meta_path, bytes).unwrap();
                    }
                    _ => unreachable!(),
                }
                Ok(())
            })
            .unwrap_err();
            let expected_code = if corruption == "flip_meta_digest" {
                "save.digest_mismatch"
            } else {
                "save.truncated"
            };
            assert_eq!(error.kind().code(), expected_code, "{corruption}");
            assert!(!root.exists(), "{corruption}: 校验失败不得发布最终槽");
            assert!(
                fs::read_dir(parent.path()).unwrap().next().is_none(),
                "{corruption}: 不得残留暂存目录或 .corrupt/.recovered"
            );
            assert!(!paths.world_meta().exists(), "{corruption}: 不得残留 meta");
        }
    }

    #[test]
    fn readback_validation_is_read_only_and_creates_no_recovery_files() {
        use crate::rules::RuleSaveSession;

        let parent = TempDir::new("v3_readback_only");
        let root = parent.path().join("slot");
        let mut app = build_app(&root, None, Some(RuleSaveSession(None)));
        spawn_island_with_chunk(app.world_mut());
        let capture = capture_world(app.world_mut(), 0, GENERATOR_VERSION).unwrap();
        let stage = parent.path().join("stage");
        fs::create_dir(&stage).unwrap();
        let stage_paths = SavePaths::new(&stage);
        write_capture(&stage_paths, &capture).unwrap();
        let meta_path = stage_paths.world_meta();
        let mut bytes = fs::read(&meta_path).unwrap();
        bytes.truncate(10);
        fs::write(&meta_path, bytes).unwrap();
        let corrupt = stage_paths.corrupt(&meta_path);
        let recovered = stage_paths.recovered(&meta_path);
        let before = save_tree(&stage);
        let error =
            super::super::save::validate_captured_slot(&stage_paths, &capture, None).unwrap_err();
        assert_eq!(error.kind().code(), "save.truncated");
        assert_eq!(save_tree(&stage), before, "只读回验不得改写或新增任何文件");
        assert!(!corrupt.exists(), "回验不得生成 .corrupt");
        assert!(!recovered.exists(), "回验不得生成 .recovered");
        assert!(!stage_paths
            .corrupt(&stage_paths.region(BodyKey::new(StableEntityId(1)), ChunkKey::ZERO,))
            .exists());
    }

    #[test]
    fn no_rules_create_publishes_through_stage_and_reads_back() {
        use crate::bevy_backend::WorldSlotMode;
        use game_engine::save::read_world_meta_with_frozen;

        let parent = TempDir::new("no_rules_create");
        let root = parent.path().join("slot");
        let paths = SavePaths::new(&root);
        let mut app = build_app(&root, None, None);
        app.insert_resource(WorldSlotMode::Create)
            .insert_resource(SaveRoot(root.clone()));
        let (body, key) = spawn_island_with_chunk(app.world_mut());
        super::super::streaming::persist_new_slot(app.world_mut());
        let status = app.world().resource::<WorldSaveStatus>();
        assert_eq!(status.saves, 1);
        assert_eq!(status.last_error, None);
        assert!(!app.world().contains_resource::<SaveBlocked>());
        assert!(root.is_dir());
        let (meta, frozen) = read_world_meta_with_frozen(&paths).unwrap().unwrap();
        assert_eq!(meta.world_tick, 0);
        assert!(frozen.is_none(), "无规则 Create 不得写 v3 冻结段");
        let region = read_region(&paths, body, key).unwrap().unwrap();
        assert!(region.chunks.contains_key(&key));
        let names: Vec<_> = fs::read_dir(parent.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            names,
            vec![std::ffi::OsString::from("slot")],
            "发布成功后不得残留 .creating-* 暂存槽"
        );
    }

    #[test]
    fn no_rules_create_write_failure_leaves_no_slot_or_stage() {
        use crate::bevy_backend::WorldSlotMode;

        let parent = TempDir::new("no_rules_write_fail");
        let root = parent.path().join("slot");
        let paths = SavePaths::new(&root);
        let mut app = build_app(&root, None, None);
        app.insert_resource(WorldSlotMode::Create)
            .insert_resource(SaveRoot(root.clone()));
        spawn_island_with_chunk(app.world_mut());
        let capture = capture_world(app.world_mut(), 0, GENERATOR_VERSION).unwrap();
        let error = publish_initial_slot(&paths, &capture, None, |stage| {
            let mut tmp = stage.world_meta().into_os_string();
            tmp.push(".tmp");
            fs::create_dir(PathBuf::from(tmp)).unwrap();
            write_capture(stage, &capture)
        })
        .unwrap_err();
        assert_eq!(error.kind().code(), "save.io");
        assert!(!root.exists(), "首次写失败不得留下最终槽或空槽");
        assert!(!paths.world_meta().exists());
        assert!(fs::read_dir(parent.path()).unwrap().next().is_none());
    }

    #[test]
    fn no_rules_create_failure_cleans_placeholder_and_blocks_start() {
        use crate::bevy_backend::WorldSlotMode;

        let parent = TempDir::new("no_rules_placeholder");
        let root = parent.path().join("slot");
        let mut app = build_app(&root, None, None);
        app.world_mut().init_resource::<Messages<AppExit>>();
        app.insert_resource(WorldSlotMode::Create)
            .insert_resource(SaveRoot(root.clone()));
        fs::create_dir(&root).unwrap();
        spawn_island_with_chunk(app.world_mut());
        app.world_mut().remove_resource::<PersistRegistry>();
        super::super::streaming::persist_new_slot(app.world_mut());
        assert!(!root.exists(), "失败必须清理 Create 占位空槽");
        assert!(fs::read_dir(parent.path()).unwrap().next().is_none());
        assert!(app.world().contains_resource::<SaveBlocked>());
        assert!(app
            .world()
            .get_resource::<crate::world::WorldLoadRejection>()
            .is_some());
        let status = app.world().resource::<WorldSaveStatus>();
        assert_eq!(status.saves, 0);
        assert!(status
            .last_error
            .as_deref()
            .is_some_and(|message| message.contains("PersistRegistry")));
        let exits: Vec<AppExit> = app
            .world_mut()
            .resource_mut::<Messages<AppExit>>()
            .drain()
            .collect();
        assert_eq!(
            exits,
            vec![AppExit::error()],
            "首帧失败必须请求退出且不 Started"
        );
    }

    #[test]
    fn create_failure_does_not_touch_existing_slot() {
        use crate::bevy_backend::WorldSlotMode;
        use crate::rules::RuleSaveSession;

        let parent = TempDir::new("create_existing_slot");
        let root = parent.path().join("slot");
        let paths = SavePaths::new(&root);
        let mut live = build_app(&root, None, Some(RuleSaveSession(None)));
        spawn_island_with_chunk(live.world_mut());
        live.world_mut().write_message(SaveNow);
        tick(&mut live);
        assert!(paths.world_meta().exists());
        let original = save_tree(&root);

        let mut app = build_app(&root, None, Some(RuleSaveSession(None)));
        app.world_mut().init_resource::<Messages<AppExit>>();
        app.insert_resource(WorldSlotMode::Create)
            .insert_resource(SaveRoot(root.clone()));
        spawn_island_with_chunk(app.world_mut());
        super::super::streaming::persist_new_slot(app.world_mut());
        assert!(app.world().contains_resource::<SaveBlocked>());
        assert_eq!(app.world().resource::<WorldSaveStatus>().saves, 0);
        let exits: Vec<AppExit> = app
            .world_mut()
            .resource_mut::<Messages<AppExit>>()
            .drain()
            .collect();
        assert_eq!(exits, vec![AppExit::error()]);
        assert_eq!(save_tree(&root), original, "已有槽不得被覆盖或触碰");
        let names: Vec<_> = fs::read_dir(parent.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("slot")]);
    }

    #[test]
    fn pending_actor_message_retries_at_next_complete_step_and_shutdown_does_not_tick() {
        use crate::rules::{RuleSaveSession, RuleTick};
        use game_engine::actor::{ActorEvent, ActorMessage, ActorProducer, ActorRuntime};
        use game_engine::save::read_world_meta_with_frozen;

        let dir = TempDir::new("v3_actor_retry");
        let mut app = build_app(dir.path(), None, Some(RuleSaveSession(None)));
        spawn_island_with_chunk(app.world_mut());
        let id = app
            .world_mut()
            .resource_mut::<StableIdAllocator>()
            .allocate();
        let target = app.world_mut().spawn(id).id();
        let archetype = crate::actor::archetype_for_player(app.world().resource::<ActorRuntime>());
        crate::actor::attach_actor(app.world_mut(), target, archetype).unwrap();
        let mut producer = ActorProducer::new(99);
        let paths = SavePaths::new(dir.path());
        app.world_mut().write_message(SaveNow);
        app.world_mut().run_schedule(FixedUpdate);
        app.world_mut().run_schedule(FixedPostUpdate);
        app.world_mut().write_message(ActorMessage {
            target,
            order: producer.next_order(),
            event: ActorEvent::Move,
        });
        app.world_mut().run_schedule(FixedLast);
        assert!(app.world().contains_resource::<PendingRuleSave>());
        assert!(!app.world().contains_resource::<SaveBlocked>());
        assert!(!paths.world_meta().exists());
        tick(&mut app);
        assert!(!app.world().contains_resource::<PendingRuleSave>());
        assert_eq!(app.world().resource::<WorldSaveStatus>().saves, 1);
        assert_eq!(
            read_world_meta_with_frozen(&paths)
                .unwrap()
                .unwrap()
                .0
                .world_tick,
            2
        );

        app.insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
            std::time::Duration::ZERO,
        ));
        app.world_mut().write_message(ActorMessage {
            target,
            order: producer.next_order(),
            event: ActorEvent::Move,
        });
        app.insert_resource(BackendShutdown);
        app.update();
        assert_eq!(app.world().resource::<WorldSaveStatus>().saves, 2);
        assert_eq!(app.world().resource::<RuleTick>().0, 2);
        assert_eq!(
            read_world_meta_with_frozen(&paths)
                .unwrap()
                .unwrap()
                .0
                .world_tick,
            2
        );
    }

    #[test]
    fn v3_failed_barrier_keeps_request_until_retry_limit_and_allows_manual_retry() {
        use crate::rules::RuleSaveSession;
        let dir = TempDir::new("v3_barrier");
        let paths = SavePaths::new(dir.path());
        let mut app = build_app(dir.path(), None, Some(RuleSaveSession(None)));
        let (body, key) = spawn_island_with_chunk(app.world_mut());
        app.world_mut().write_message(SaveNow);
        tick(&mut app);
        let original = fs::read(paths.world_meta()).unwrap();
        let region = fs::read(paths.region(body, key)).unwrap();
        let mut store = app.world_mut().resource_mut::<SaveStore>();
        store.shutdown_worker();
        store.write(body, key, pending_record(3)).unwrap();
        app.world_mut().write_message(SaveNow);
        for attempt in 0..=MAX_RULE_SAVE_RETRIES {
            tick(&mut app);
            assert_eq!(
                app.world().contains_resource::<PendingRuleSave>(),
                attempt < MAX_RULE_SAVE_RETRIES
            );
            assert_eq!(fs::read(paths.world_meta()).unwrap(), original);
            assert_eq!(fs::read(paths.region(body, key)).unwrap(), region);
        }
        assert!(app
            .world()
            .resource::<WorldSaveStatus>()
            .last_error
            .as_deref()
            .unwrap()
            .contains("上限"));
        let config = app.world().resource::<SaveConfig>().clone();
        app.insert_resource(SaveStore::new(config));
        app.world_mut().write_message(SaveNow);
        tick(&mut app);
        assert_eq!(app.world().resource::<WorldSaveStatus>().saves, 2);
        assert_eq!(app.world().resource::<WorldSaveStatus>().last_error, None);
    }

    #[test]
    fn explicit_v3_restores_existing_entities_and_continues_simulation_clock() {
        use crate::privacy::ExactHealth;
        use crate::rules::{RuleSaveSession, RuleTick};
        use game_engine::save::read_world_meta_with_frozen;

        let dir = TempDir::new("v3_resume");
        let paths = SavePaths::new(dir.path());
        let mut live = build_app(dir.path(), Some(1), Some(RuleSaveSession(None)));
        let (body, chunk) = spawn_island_with_chunk(live.world_mut());
        let stable = live
            .world_mut()
            .resource_mut::<StableIdAllocator>()
            .allocate();
        live.world_mut().spawn((
            stable,
            Persist {
                prototype_type_id: 7,
            },
            ChunkAnchor::new(body, chunk),
            ExactHealth::full(12),
        ));
        tick(&mut live);
        assert_eq!(live.world().resource::<WorldSaveStatus>().last_error, None);
        tick(&mut live);
        assert_eq!(live.world().resource::<WorldSaveStatus>().last_error, None);
        let (meta, frozen) = read_world_meta_with_frozen(&paths).unwrap().unwrap();
        assert_eq!(meta.world_tick, 2);
        assert!(frozen.is_some());
        drop(live);

        let mut replay = build_app(dir.path(), Some(1), Some(RuleSaveSession(frozen)));
        let loaded = load_world(replay.world_mut(), &paths, 1).unwrap().unwrap();
        assert_eq!(loaded.stats.entities, 1);
        let entity = replay
            .world()
            .resource::<StableEntityIndex>()
            .entity(stable)
            .unwrap();
        assert_eq!(
            replay.world().get::<ExactHealth>(entity).unwrap().current,
            12
        );
        assert_eq!(
            replay.world().get::<ChunkAnchor>(entity).unwrap().chunk,
            chunk
        );
        assert_eq!(replay.world().resource::<RuleTick>().0, 2);
        tick(&mut replay);
        let (meta, frozen) = read_world_meta_with_frozen(&paths).unwrap().unwrap();
        assert_eq!(meta.world_tick, 3);
        assert!(frozen.is_some());
    }

    #[test]
    fn v3_rechecks_preloaded_sections_and_refuses_identity_changes_before_writes() {
        use crate::rules::RuleSaveSession;
        use game_engine::save::read_world_meta_with_frozen;

        let dir = TempDir::new("v3_changed");
        let paths = SavePaths::new(dir.path());
        let mut live = build_app(dir.path(), Some(1), Some(RuleSaveSession(None)));
        let (body, chunk) = spawn_island_with_chunk(live.world_mut());
        tick(&mut live);
        assert_eq!(live.world().resource::<WorldSaveStatus>().last_error, None);
        let (_, frozen) = read_world_meta_with_frozen(&paths).unwrap().unwrap();
        let mut candidate = build_app(dir.path(), None, Some(RuleSaveSession(frozen)));
        tick(&mut live);
        let original = fs::read(paths.world_meta()).unwrap();
        let region = fs::read(paths.region(body, chunk)).unwrap();
        assert!(load_world(candidate.world_mut(), &paths, 1).is_err());
        assert!(candidate.world().contains_resource::<SaveBlocked>());
        assert!(candidate.world().resource::<IslandRegistry>().is_empty());
        let mut capture = capture_world(live.world_mut(), 2, 1).unwrap();
        capture.frozen.as_mut().unwrap().definition_fingerprint[0] ^= 1;
        capture.regions.clear();
        capture.deletions.insert((body, chunk));
        assert!(write_capture(&paths, &capture).is_err());
        assert_eq!(fs::read(paths.world_meta()).unwrap(), original);
        assert_eq!(fs::read(paths.region(body, chunk)).unwrap(), region);
    }

    #[test]
    fn save_now_writes_meta_and_regions_that_round_trip() {
        let dir = TempDir::new("round_trip");
        let mut app = test_app(dir.path(), None);
        let (body, chunk) = spawn_island_with_chunk(app.world_mut());

        app.world_mut().write_message(SaveNow);
        tick(&mut app);

        let paths = SavePaths::new(dir.path());
        assert!(paths.world_meta().exists(), "world.meta 必须落盘");
        assert!(
            paths.region(body, chunk).exists(),
            "对应的 region 文件必须落盘：{:?}",
            paths.region(body, chunk)
        );

        let expected = capture_world(app.world_mut(), 1, GENERATOR_VERSION).expect("原世界可采集");
        assert_eq!(
            read_world_meta(&paths).expect("读 meta"),
            Some(expected.meta.clone()),
            "磁盘 meta 必须与原世界的采集结果逐字段相等"
        );
        assert!(!expected.regions.is_empty());
        for ((body, region_key), file) in &expected.regions {
            let anchor = *file.chunks.keys().next().expect("采集不会产生空 region");
            assert_eq!(*region_key, game_engine::save::region_of(anchor));
            assert_eq!(
                read_region(&paths, *body, anchor)
                    .expect("读 region")
                    .as_ref(),
                Some(file),
                "region 内容必须逐字节相等（等价于块内容哈希一致）"
            );
        }

        // 用 load_world 回读，再采集一次：meta 与 region 都必须和原世界一致。
        let mut loaded = bare_world(0);
        let info = load_world(&mut loaded, &paths, GENERATOR_VERSION)
            .expect("读档成功")
            .expect("world.meta 必须存在");
        assert_eq!(info.world_tick, 1);
        assert_eq!(info.stats.bodies, 1);
        assert_eq!(info.stats.entities, 0);

        let recaptured = capture_world(&mut loaded, 1, GENERATOR_VERSION).expect("回读世界可采集");
        assert_eq!(recaptured.meta, expected.meta, "回读后 meta 必须一致");
        assert_eq!(recaptured.regions, expected.regions, "回读后块内容必须一致");
    }

    /// 读档被拒绝后世界处于 [SaveBlocked]：手动 SaveNow 不得产生任何文件。
    ///
    /// 这条闸门同时挡住自动存档与退出补跑帧（三者都汇到 perform_save），
    /// 是「绝不覆盖原档」的最后一道保险。
    #[test]
    fn save_blocked_prevents_save_now_from_writing_files() {
        let dir = TempDir::new("save_blocked");
        let mut app = test_app(dir.path(), None);
        spawn_island_with_chunk(app.world_mut());
        app.world_mut().insert_resource(SaveBlocked);

        app.world_mut().write_message(SaveNow);
        tick(&mut app);

        let paths = SavePaths::new(dir.path());
        assert!(
            !paths.world_meta().exists(),
            "SaveBlocked 存在时不得写 world.meta：{:?}",
            paths.world_meta()
        );
        assert!(
            !dir.path().join("regions").exists(),
            "SaveBlocked 存在时不得写 region：{:?}",
            dir.path().join("regions")
        );
        // 闸门是「跳过」而不是「失败」：不记录 last_error，状态保持干净。
        let status = app.world().resource::<WorldSaveStatus>();
        assert_eq!(status.saves, 0);
        assert_eq!(status.last_error, None);
    }

    #[test]
    fn rule_fault_blocks_capture_autosave_manual_and_shutdown_before_quiesce() {
        let dir = TempDir::new("fault");
        let mut app = test_app(dir.path(), Some(1));
        let (body, key) = spawn_island_with_chunk(app.world_mut());
        app.insert_resource(crate::rules::RuleFault(Some("failed step".into())));
        assert!(capture_world(app.world_mut(), 1, 1).is_err());
        tick(&mut app);
        assert!(app.world().contains_resource::<SaveBlocked>());
        app.world_mut().write_message(SaveNow);
        tick(&mut app);
        app.world()
            .resource::<SaveStore>()
            .write(body, key, pending_record(1))
            .unwrap();
        app.insert_resource(BackendShutdown);
        save_on_shutdown(app.world_mut());
        let status = app.world().resource::<WorldSaveStatus>();
        assert_eq!(status.saves, 0);
        assert!(status
            .last_error
            .as_deref()
            .unwrap()
            .contains("failed step"));
        assert_eq!(app.world().resource::<SaveStore>().dirty_count(), 1);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn new_simulation_host_blocks_legacy_save_entries_without_writing() {
        for use_compiled_host in [false, true] {
            let tag = if use_compiled_host {
                "new_host_compiled"
            } else {
                "new_host_sim"
            };

            let dir = TempDir::new(tag);
            let mut app = test_app(dir.path(), Some(1));
            let (body, key) = spawn_island_with_chunk(app.world_mut());
            if use_compiled_host {
                app.insert_resource(
                    crate::simulation_rules::CompiledSurvivalHost::builtin()
                        .expect("内置生存宿主应编译成功"),
                );
            } else {
                app.insert_resource(game_engine::simulation::SimulationState::default());
            }

            tick(&mut app);
            assert!(app.world().contains_resource::<SaveBlocked>());
            {
                let status = app.world().resource::<WorldSaveStatus>();
                assert_eq!(status.saves, 0);
                assert!(status.last_error.as_deref().is_some_and(|error| {
                    error.contains("SimulationState") || error.contains("CompiledSurvivalHost")
                }));
            }
            assert_eq!(
                fs::read_dir(dir.path()).unwrap().count(),
                0,
                "屏障必须在任何落盘前失败"
            );

            app.world()
                .resource::<SaveStore>()
                .write(body, key, pending_record(1))
                .unwrap();
            app.world_mut().write_message(SaveNow);
            tick(&mut app);
            app.insert_resource(BackendShutdown);
            save_on_shutdown(app.world_mut());
            assert_eq!(
                app.world().resource::<SaveStore>().dirty_count(),
                1,
                "旧路径不得 Flush 待写块"
            );
            assert_eq!(
                fs::read_dir(dir.path()).unwrap().count(),
                0,
                "手动、自动与退出存档都不得写盘"
            );
            app.world_mut()
                .resource_mut::<SaveStore>()
                .shutdown_worker();
        }
    }

    #[test]
    fn no_rules_replica_and_runtime_role_switch_block_legacy_save_and_flush() {
        for (role, expected) in [
            (crate::rules::SimulationRole::ClientReplica, "replica"),
            (crate::rules::SimulationRole::ReadOnly, "read-only"),
        ] {
            let tag = if expected == "replica" {
                "role_replica"
            } else {
                "role_readonly"
            };
            let dir = TempDir::new(tag);
            let mut app = test_app(dir.path(), Some(1));
            let (body, key) = spawn_island_with_chunk(app.world_mut());
            app.insert_resource(crate::rules::SimulationRole::OfflineAuthority);
            assert!(
                capture_world(app.world_mut(), 0, GENERATOR_VERSION).is_ok(),
                "合法无规则权威必须仍可采集"
            );

            // 运行中从权威切到副本/只读，旧 SaveStore 写句柄仍在。
            app.insert_resource(role);
            app.world()
                .resource::<SaveStore>()
                .write(body, key, pending_record(1))
                .unwrap();
            tick(&mut app);

            assert!(app.world().contains_resource::<SaveBlocked>());
            {
                let status = app.world().resource::<WorldSaveStatus>();
                assert_eq!(status.saves, 0);
                assert!(status
                    .last_error
                    .as_deref()
                    .is_some_and(|error| error.contains(expected)));
            }
            assert_eq!(
                app.world().resource::<SaveStore>().dirty_count(),
                1,
                "角色切换后旧写句柄不得被 Flush"
            );
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);

            app.world_mut().write_message(SaveNow);
            tick(&mut app);
            app.insert_resource(BackendShutdown);
            save_on_shutdown(app.world_mut());
            assert_eq!(
                app.world().resource::<SaveStore>().dirty_count(),
                1,
                "手动与退出存档也不得写盘"
            );
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
            app.world_mut()
                .resource_mut::<SaveStore>()
                .shutdown_worker();
        }
    }

    #[test]
    fn real_rule_fault_blocks_save_paths_and_keeps_reason() {
        use crate::rules::{RuleFault, RuleSaveSession, RuleTick};

        let dir = TempDir::new("real_fault_save");
        let mut app = build_app(dir.path(), Some(1), Some(RuleSaveSession(None)));
        let (body, key) = spawn_island_with_chunk(app.world_mut());
        app.insert_resource(RuleTick(u64::MAX));
        tick(&mut app);

        let fault = app
            .world()
            .resource::<RuleFault>()
            .0
            .clone()
            .expect("rule tick overflow must fault");
        assert!(fault.contains("overflow"), "{fault}");
        assert!(app.world().contains_resource::<SaveBlocked>());
        assert!(capture_world(app.world_mut(), 1, GENERATOR_VERSION).is_err());
        {
            let status = app.world().resource::<WorldSaveStatus>();
            assert_eq!(status.saves, 0);
            assert!(status
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains(&fault)));
        }

        app.world_mut().write_message(SaveNow);
        tick(&mut app);
        app.world()
            .resource::<SaveStore>()
            .write(body, key, pending_record(1))
            .unwrap();
        app.insert_resource(BackendShutdown);
        save_on_shutdown(app.world_mut());

        let status = app.world().resource::<WorldSaveStatus>();
        assert_eq!(status.saves, 0);
        assert!(status
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains(&fault)));
        assert_eq!(app.world().resource::<SaveStore>().dirty_count(), 1);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        app.world_mut()
            .resource_mut::<SaveStore>()
            .shutdown_worker();
    }

    #[test]
    fn cleanup_deferred_despawn_precedes_same_tick_save() {
        let dir = TempDir::new("cleanup");
        let mut app = test_app(dir.path(), Some(1));
        let (body, _) = spawn_island_with_chunk(app.world_mut());
        let id = app
            .world_mut()
            .resource_mut::<StableIdAllocator>()
            .allocate();
        let entity = app
            .world_mut()
            .spawn((
                id,
                Persist {
                    prototype_type_id: 7,
                },
                ChunkAnchor::new(body, ChunkKey::ZERO),
            ))
            .id();
        tick(&mut app);
        app.add_systems(
            FixedUpdate,
            (move |mut commands: Commands| {
                commands.entity(entity).despawn();
            })
            .in_set(crate::gameplay::GameplaySet::Cleanup),
        );
        tick(&mut app);
        let paths = SavePaths::new(dir.path());
        let loaded = load_world(&mut bare_world(0), &paths, 1).unwrap().unwrap();
        assert_eq!(loaded.world_tick, 2);
        assert_eq!(loaded.stats.entities, 0);
    }

    #[test]
    fn save_now_uses_streaming_generator_version() {
        let dir = TempDir::new("stream_version");
        let mut app = test_app(dir.path(), None);
        // 与默认版本区分开：SaveNow 必须读这个资源，而不是某个写死的值。
        app.insert_resource(VoxelStreamConfig {
            generator_version: 7,
            ..VoxelStreamConfig::default()
        });
        let (body, chunk) = spawn_island_with_chunk(app.world_mut());

        app.world_mut().write_message(SaveNow);
        tick(&mut app);

        let paths = SavePaths::new(dir.path());
        let file = read_region(&paths, body, chunk)
            .expect("读 region")
            .expect("region 必须落盘");
        assert_eq!(
            file.chunks
                .get(&chunk)
                .expect("块记录必须存在")
                .generator_version,
            7,
            "SaveNow 必须采用 VoxelStreamConfig 的版本"
        );
    }

    #[test]
    fn save_now_without_streaming_config_reports_error() {
        let dir = TempDir::new("missing_stream_config");
        let mut app = test_app(dir.path(), None);
        app.world_mut().remove_resource::<VoxelStreamConfig>();
        spawn_island_with_chunk(app.world_mut());

        app.world_mut().write_message(SaveNow);
        tick(&mut app);

        // 不允许默认值兜底：没有版本号就报错、不落盘。
        let status = app.world().resource::<WorldSaveStatus>();
        assert_eq!(status.saves, 0);
        let error = status
            .last_error
            .as_deref()
            .expect("缺配置必须留下 last_error");
        assert!(
            error.contains("VoxelStreamConfig"),
            "last_error 要写清缺的是哪个资源：{error}"
        );
        assert!(!SavePaths::new(dir.path()).world_meta().exists());
    }

    #[test]
    fn no_trigger_does_no_io() {
        let dir = TempDir::new("no_trigger");
        let mut app = test_app(dir.path(), None);
        spawn_island_with_chunk(app.world_mut());

        for _ in 0..3 {
            tick(&mut app);
        }

        let paths = SavePaths::new(dir.path());
        assert!(!paths.world_meta().exists(), "没有触发就不该有 world.meta");
        assert_eq!(
            fs::read_dir(dir.path()).expect("临时目录存在").count(),
            0,
            "没有触发时目录里不该有任何文件"
        );
        let status = app.world().resource::<WorldSaveStatus>();
        assert_eq!(status.saves, 0);
        assert_eq!(status.last_world_tick, None);
        assert_eq!(status.last_error, None);
    }

    #[test]
    fn two_save_now_messages_save_twice() {
        let dir = TempDir::new("twice");
        let mut app = test_app(dir.path(), None);
        spawn_island_with_chunk(app.world_mut());

        app.world_mut().write_message(SaveNow);
        tick(&mut app);
        {
            let status = app.world().resource::<WorldSaveStatus>();
            assert_eq!(status.saves, 1);
            assert_eq!(status.last_world_tick, Some(1));
            assert_eq!(status.last_error, None);
        }

        app.world_mut().write_message(SaveNow);
        tick(&mut app);
        {
            let status = app.world().resource::<WorldSaveStatus>();
            assert_eq!(status.saves, 2, "第二次 SaveNow 也必须落盘");
            assert_eq!(
                status.last_world_tick,
                Some(2),
                "last_world_tick 必须是最新 tick"
            );
            assert_eq!(status.last_error, None, "第二次不报错");
        }

        let meta = read_world_meta(&SavePaths::new(dir.path()))
            .expect("读 meta")
            .expect("world.meta 必须存在");
        assert_eq!(meta.world_tick, 2, "meta 里的 tick 必须是最后一次");
    }

    #[test]
    fn autosave_fires_on_interval_boundaries() {
        let dir = TempDir::new("autosave");
        let mut app = test_app(dir.path(), Some(3));
        spawn_island_with_chunk(app.world_mut());
        let paths = SavePaths::new(dir.path());

        for tick_index in 1..=7_u64 {
            tick(&mut app);
            let status = app.world().resource::<WorldSaveStatus>();
            let expected_saves = match tick_index {
                1 | 2 => 0,
                3..=5 => 1,
                _ => 2,
            };
            assert_eq!(
                status.saves, expected_saves,
                "第 {tick_index} 个 tick 的存档次数不对"
            );
            if expected_saves == 0 {
                assert_eq!(status.last_world_tick, None);
                assert!(
                    !paths.world_meta().exists(),
                    "第 {tick_index} tick 之前不该落盘"
                );
            } else {
                let last_due = (tick_index / 3) * 3;
                assert_eq!(status.last_world_tick, Some(last_due));
                assert_eq!(status.last_error, None);
            }
        }

        let status = app.world().resource::<WorldSaveStatus>();
        assert_eq!(status.saves, 2, "1..=7 个 tick 只在 3、6 落盘");
        let meta = read_world_meta(&paths)
            .expect("读 meta")
            .expect("world.meta 必须存在");
        assert_eq!(meta.world_tick, 6);
    }

    #[test]
    fn autosave_zero_means_every_tick() {
        let dir = TempDir::new("autosave_zero");
        let mut app = test_app(dir.path(), Some(0));
        spawn_island_with_chunk(app.world_mut());

        for tick_index in 1..=4_u64 {
            tick(&mut app);
            let status = app.world().resource::<WorldSaveStatus>();
            assert_eq!(status.saves, tick_index, "Some(0) 必须每个 tick 都存");
            assert_eq!(status.last_world_tick, Some(tick_index));
        }
        assert_eq!(app.world().resource::<WorldSaveStatus>().saves, 4);
        assert!(SavePaths::new(dir.path()).world_meta().exists());
    }

    #[test]
    fn missing_persist_registry_does_not_panic_and_does_not_write() {
        let dir = TempDir::new("missing_registry");
        let mut app = test_app(dir.path(), None);
        app.world_mut().remove_resource::<PersistRegistry>();

        app.world_mut().write_message(SaveNow);
        tick(&mut app);

        let paths = SavePaths::new(dir.path());
        let status = app.world().resource::<WorldSaveStatus>();
        assert_eq!(status.saves, 0, "失败不能计入成功次数");
        assert_eq!(status.last_world_tick, None);
        let error = status
            .last_error
            .as_deref()
            .expect("失败必须留下 last_error");
        assert!(
            error.contains("PersistRegistry"),
            "last_error 要写清缺的是哪个资源：{error}"
        );
        assert!(!paths.world_meta().exists(), "采集失败时不能写 world.meta");
        assert!(
            !paths.body_dir(BodyKey::new(StableEntityId(1))).exists(),
            "采集失败时不该建 body 目录"
        );
    }

    #[test]
    fn persisted_entity_round_trips_into_its_body_and_chunk() {
        let dir = TempDir::new("persist_entity");
        let mut app = test_app(dir.path(), None);

        let (body, chunk) = spawn_island_with_chunk(app.world_mut());
        let stable = app
            .world_mut()
            .resource_mut::<StableIdAllocator>()
            .allocate();
        app.world_mut().spawn((
            stable,
            Persist {
                prototype_type_id: 9,
            },
            ChunkAnchor::new(body, chunk),
        ));

        app.world_mut().write_message(SaveNow);
        tick(&mut app);

        // 直接查磁盘：实体必须落在正确的 (body, chunk) 记录里。
        let paths = SavePaths::new(dir.path());
        let file = read_region(&paths, body, chunk)
            .expect("读 region")
            .expect("region 文件必须存在");
        let record = file.chunks.get(&chunk).expect("块记录必须存在");
        let ids: Vec<u64> = record.entities.iter().map(|e| e.stable_entity_id).collect();
        assert_eq!(ids, vec![stable.0], "实体必须只出现在它自己的块里");
        assert!(record.content.is_some(), "有体素的块必须带 content");
        let saved_version = app
            .world()
            .resource::<VoxelStreamConfig>()
            .generator_version;
        assert_eq!(
            record.generator_version, saved_version,
            "落盘版本必须等于 SaveNow 读取的 VoxelStreamConfig"
        );

        // 回读：实体与体素都要恢复到同一个 body / chunk。
        let mut loaded = bare_world(0);
        load_world(&mut loaded, &paths, GENERATOR_VERSION)
            .expect("读档成功")
            .expect("world.meta 必须存在");
        let loaded_entity = loaded
            .resource::<StableEntityIndex>()
            .entity(stable)
            .expect("Persist 实体必须按稳定 ID 恢复");
        assert!(loaded.get::<StableEntityId>(loaded_entity).is_some());

        let body_entity = loaded
            .resource::<StableEntityIndex>()
            .entity(body.stable_id())
            .expect("body 必须恢复");
        let volume = loaded
            .get::<VoxVolume>(body_entity)
            .expect("body 必须带 VoxVolume");
        assert!(volume.contains_chunk(&chunk), "块必须装回原来的 body");
    }

    /// 一条不在任何 VoxVolume 里、但组合合法的块记录（content 对存档层是不透明
    /// 字节，不要求能装回 VoxTree）。
    fn pending_record(marker: u8) -> ChunkRecord {
        ChunkRecord {
            generator_version: GENERATOR_VERSION,
            content: Some(vec![marker; 8]),
            proposals: Vec::new(),
            entities: Vec::new(),
        }
    }

    #[test]
    fn save_now_quiesces_pending_store_writes_before_capture() {
        let dir = TempDir::new("quiesce_before_capture");
        let mut app = test_app(dir.path(), None);
        let (body, loaded) = spawn_island_with_chunk(app.world_mut());
        let pending = ChunkKey::new(3, 0, 0); // 与已加载块 (2,0,0) 同 region
        assert_eq!(region_of(pending), region_of(loaded));

        // 把 Flush 周期调大：本 tick 的 SaveSet::Flush 不会提前把这条写交给
        // 后台，只有 SaveNow 前的屏障会做——否则测不到屏障本身。
        app.insert_resource(SaveStore::new(SaveConfig {
            root: dir.path().to_path_buf(),
            flush_interval_ticks: 1000,
            ..SaveConfig::default()
        }));
        let version = app
            .world()
            .resource::<SaveStore>()
            .write(body, pending, pending_record(0xAB))
            .expect("写缓冲");
        {
            let store = app.world().resource::<SaveStore>();
            assert_eq!(store.dirty_count(), 1, "前提：这条写还只在缓冲里");
            assert_eq!(store.committed_version(body, pending), None);
        }

        app.world_mut().write_message(SaveNow);
        tick(&mut app);

        let paths = SavePaths::new(dir.path());
        let file = read_region(&paths, body, pending)
            .expect("读 region")
            .expect("屏障必须先把它落盘");
        assert!(
            file.chunks.contains_key(&pending),
            "屏障必须先把待写块交给后台并落盘"
        );
        assert!(
            file.chunks.contains_key(&loaded),
            "capture 里已加载的块也必须保留（合并写生效）"
        );
        assert!(
            app.world()
                .resource::<SaveStore>()
                .is_committed(body, pending, version),
            "屏障返回时落盘确认必须已经回收"
        );
        let status = app.world().resource::<WorldSaveStatus>();
        assert_eq!(status.saves, 1);
        assert_eq!(status.last_world_tick, Some(1));
        assert_eq!(status.last_error, None);
    }

    #[test]
    fn failed_pending_unload_keeps_ownership_and_retries_before_meta() {
        use crate::voxel::stream::{PendingUnload, PendingUnloads};
        use game_engine::residency::Residency;

        let dir = TempDir::new("unload_retry");
        let mut app = test_app(dir.path(), None);
        let (body, key) = spawn_island_with_chunk(app.world_mut());
        let paths = SavePaths::new(dir.path());
        let target = paths.region(body, key);
        fs::create_dir_all(&target).unwrap();
        let version = app
            .world()
            .resource::<SaveStore>()
            .write(body, key, pending_record(7))
            .unwrap();
        let mut pending = PendingUnloads::default();
        pending.0.insert(
            (body, key),
            PendingUnload {
                from: Residency::Data,
                version: Some(version),
                failed: false,
            },
        );
        app.insert_resource(pending);
        perform_save(app.world_mut(), 1);
        assert!(app
            .world()
            .resource::<WorldSaveStatus>()
            .last_error
            .as_deref()
            .unwrap()
            .contains("卸载"));
        assert!(!paths.world_meta().exists());
        assert!(app
            .world()
            .resource::<PendingUnloads>()
            .0
            .contains_key(&(body, key)));
        fs::remove_dir(&target).unwrap();
        perform_save(app.world_mut(), 2);
        assert!(app
            .world()
            .resource::<SaveStore>()
            .is_committed(body, key, version));
        assert_eq!(
            app.world().resource::<WorldSaveStatus>().last_world_tick,
            Some(2)
        );
    }

    #[test]
    fn save_now_continues_when_barrier_leaves_dirty_writes() {
        let dir = TempDir::new("quiesce_dirty_after");
        let mut app = test_app(dir.path(), None);
        let (body, loaded) = spawn_island_with_chunk(app.world_mut());
        let pending = ChunkKey::new(6, 0, 0); // region (1,0,0)，与已加载块分开
        assert_ne!(region_of(pending), region_of(loaded));
        let paths = SavePaths::new(dir.path());
        // 目标位置被目录占住：这条待写块的后台写永久失败，apply_write 会把它
        // 重新标脏；屏障对此只保证“没有在途写”，所以应返回 Ok。
        fs::create_dir_all(paths.region(body, pending)).expect("占位目录");

        app.insert_resource(SaveStore::new(SaveConfig {
            root: dir.path().to_path_buf(),
            flush_interval_ticks: 1000,
            ..SaveConfig::default()
        }));
        app.world()
            .resource::<SaveStore>()
            .write(body, pending, pending_record(0xCD))
            .expect("写缓冲");

        app.world_mut().write_message(SaveNow);
        tick(&mut app);

        // 屏障 Ok（但有残留脏块）不能阻止本次快照：当前世界本身必须落盘。
        let status = app.world().resource::<WorldSaveStatus>();
        assert_eq!(status.saves, 1, "有残留脏块时仍应写完当前快照");
        assert_eq!(status.last_world_tick, Some(1));
        assert_eq!(status.last_error, None);
        assert!(paths.world_meta().exists(), "meta 必须写入");
        assert!(
            paths.region(body, loaded).is_file(),
            "已加载块照常落盘，不受另一个 region 写失败影响"
        );
        let store = app.world().resource::<SaveStore>();
        assert_eq!(store.committed_version(body, pending), None);
        assert!(store.dirty_count() > 0, "失败的块要留脏，等后续 Flush 重试");
    }

    #[test]
    fn shutdown_triggers_one_save_and_clears_marker() {
        let dir = TempDir::new("shutdown");
        let mut app = test_app(dir.path(), None);
        let (body, chunk) = spawn_island_with_chunk(app.world_mut());

        // 模拟 runner 的退出分支：插标记后补跑一帧 update，退出存档挂在 Last。
        app.world_mut().insert_resource(BackendShutdown);
        app.update();

        let paths = SavePaths::new(dir.path());
        let status = app.world().resource::<WorldSaveStatus>();
        assert_eq!(status.saves, 1, "退出标记必须触发一次存档");
        assert!(paths.world_meta().exists(), "退出存档必须写 world.meta");
        assert!(
            paths.region(body, chunk).exists(),
            "已标编辑的块必须落盘：{:?}",
            paths.region(body, chunk)
        );
        assert!(
            app.world().get_resource::<BackendShutdown>().is_none(),
            "退出标记必须被移除（一次性）"
        );

        // 同一标记不能触发第二次：后续 update 的 Last 只看到标记已不在。
        app.update();
        assert_eq!(
            app.world().resource::<WorldSaveStatus>().saves,
            1,
            "退出标记已消费，第二次 update 不能再存"
        );
    }
}
