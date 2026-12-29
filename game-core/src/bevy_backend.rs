//! 后台 Bevy App 的 game-core 装配。
//!
//! runner / 通道 / 生命周期在 game-engine::backend；这里只提供本游戏的
//! 配置、demo / perf / 体素地形组合与 FFI 入口。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bevy::prelude::*;
use crossbeam_channel::{Receiver, Sender};

use game_engine::backend::{self, EngineConfig, GameModule, ModuleBuildFailure};
#[cfg(test)]
use game_engine::input::ResolvedActions;
use game_engine::residency::MemorySoftLimitHandle;
use game_engine::save::{read_world_meta_with_frozen, FrozenWorld, SavePaths, WorldMeta};

use crate::app::{CoreGameBuilder, GameDefinition};
use crate::dev::demo::DemoPlugin;
use crate::mods::{default_core_mods, CoreMods};
use crate::package::{collect_active_mod_ui, ActiveModUi, LoadedPackage};
use crate::rules::{source::Options as RuleOptions, RuleSaveSession, RuleTraceHandle};
use crate::spec::{ClientBridge, CoreSpec, SessionTables};
use crate::static_data::ObjectTablesHandle;
use crate::voxel::terrain::{TerrainConfig, TerrainMode, VoxelLodHandle, VoxelLodRuntime};
use crate::world::streaming::ObserverDrivenStreamingPlayer;
use crate::world::{
    default_plugin_selection, intern_plugin_selection, resolve_plugins_for_role, ModuleRole,
    SaveRoot, WorldLoadRejectionHandle, PLUGIN_REGISTRY,
};

pub mod compiled_survival;
pub use compiled_survival::{
    run_bevy_backend_compiled_survival, run_bevy_backend_compiled_survival_with_tables,
};

// 消息类型由引擎定义，重导出保持 godot 侧路径不变。
pub use game_engine::backend::{BevyControlMsg, BevyLifecycleMsg, FromBevy};
// 内存软上限句柄同理：FFI 只依赖 game-core，不直接依赖 game-engine。
pub use game_engine::residency::{
    MemorySoftLimitHandle as MemoryLimitHandle, MemorySoftLimitOverride,
};

/// 玩家入口必须区分创建与打开，不能将加载失败降级为生成新世界。
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WorldSlotMode {
    /// 兼容原有开发 / 测试入口，不保证严格读档行为。
    #[default]
    Auto,
    /// 用选中的 packages、plugins、世界参数创建一个此前不存在的目录。
    Create,
    /// 只按存档装配；packages 是候选包，调用方的 plugins 和参数覆盖无效。
    Open,
}

/// 可玩的流式世界至少需要这些插件；校验以展开依赖后的 profile 为准。
pub const REQUIRED_WORLD_PLUGINS: &[&str] = &[
    "input",
    "presentation",
    "stable_id",
    "spatial",
    "aoi",
    "world",
    "game_voxel",
    "terrain",
    "streaming",
    "voxel_mesh_refresh",
    "sync_register",
];

fn slot_error(code: &str, message: impl Into<String>) -> ModuleBuildFailure {
    ModuleBuildFailure {
        code: code.into(),
        message: message.into(),
    }
}

fn host_module_role(read_only: bool) -> ModuleRole {
    if read_only {
        ModuleRole::ReadOnly
    } else {
        ModuleRole::Authority
    }
}

/// 规则运行时需要 gameplay 提供阶段/输入、death 提供生命/伤害/死亡绑定。
/// 裁剪掉这两者的 profile 保持无规则，不能在正式建档时被强制补规则。
fn profile_supports_rules(selection: &[&str]) -> bool {
    resolve_plugins_for_role(selection, ModuleRole::Authority).is_ok_and(|entries| {
        let has = |id: &str| entries.iter().any(|entry| entry.id == id);
        has("gameplay") && has("death")
    })
}

/// 只读获取存档元数据；文件损坏或缺失时返回结构化错误，不尝试建档。
pub fn read_slot_meta(root: &std::path::Path) -> Result<WorldMeta, ModuleBuildFailure> {
    read_slot(root).map(|(meta, _)| meta)
}

/// 只读复制草稿。复用普通读档的恢复文件选择、版本检查及冻结计划校验。
pub fn read_creation_config(
    root: &std::path::Path,
) -> Result<(WorldMeta, Option<crate::rules::source::Options>), ModuleBuildFailure> {
    let (meta, frozen) = read_slot(root)?;
    let options = if let Some(mut data) = frozen {
        crate::world::save::take_viewer_spawn(&mut data)
            .map_err(|e| slot_error("save.viewer_spawn", e.to_string()))?;
        let (rules, _) = crate::rules::RuleCheckpoint::prepare_frozen(&data)
            .map_err(|e| slot_error("save.invalid_rules", e))?;
        Some(
            rules
                .creation_options()
                .map_err(|e| slot_error("save.invalid_rules", e))?,
        )
    } else {
        crate::world::load::require_writable_meta(&SavePaths::read_only(root), &meta)
            .map_err(|err| slot_error(err.kind().code(), err.to_string()))?;
        None
    };
    Ok((meta, options))
}

fn read_slot(
    root: &std::path::Path,
) -> Result<(WorldMeta, Option<FrozenWorld>), ModuleBuildFailure> {
    read_world_meta_with_frozen(&SavePaths::read_only(root))
        .map_err(|err| slot_error(err.kind().code(), err.to_string()))?
        .ok_or_else(|| slot_error("save.not_found", format!("存档不存在：{}", root.display())))
}

/// 仅用于 Auto 解码失败时区分旧档恢复与 v3 拒绝，不在这里解析模块。
pub(crate) fn has_frozen_header(paths: &SavePaths) -> bool {
    has_world_header(paths, |version| version >= 3)
}

fn has_world_header(paths: &SavePaths, matches_version: impl Fn(u16) -> bool) -> bool {
    use std::io::Read;
    let main = paths.world_meta();
    [paths.recovered(&main), main].iter().any(|path| {
        let mut header = [0; 10];
        std::fs::File::open(path)
            .and_then(|mut file| file.read_exact(&mut header))
            .is_ok()
            && header[..8] == game_engine::save::WORLD_MAGIC
            && matches_version(u16::from_le_bytes([header[8], header[9]]))
    })
}

/// 后台 Bevy 实例的配置参数。
#[derive(Debug, Clone)]
pub struct BevyBackendConfig {
    /// 候选快照；客户端必须等到同会话 Started 后才可读取。
    pub session_tables_tx: Option<Sender<SessionTables>>,
    pub runner_hz: f64,
    pub fixed_hz: f64,
    /// 是否挂载演示插件（crate::dev::demo）。
    pub enable_demo: bool,
    /// 挂载性能测试场景并生成该数量的实体（Some 时取代 demo）。
    pub perf_entity_count: Option<usize>,
    /// 体素地形参数（Some 时启用；Godot 体素 demo / perf 用）。地形由 TerrainPlugin 装配：
    /// 配置在 `GameVoxelPlugin` / `TerrainPlugin` 之前插入，体素数据只以组件存在（`VoxVolume` 等）。
    pub terrain: Option<TerrainConfig>,
    /// 体素性能场景：true 时额外挂 VoxelPerfPlugin（移动观察者压表现链路）。
    pub terrain_perf: bool,
    /// 游戏内容测试场景：静态体素平台 + 带碰撞玩家（见 `dev::gameplay_test`）。
    pub gameplay_test: bool,
    /// 体素 demo 观察者：在地形上生成可编辑的玩家 + 相机（见 `dev::voxel_viewer`）。
    pub voxel_viewer: bool,
    /// Godot -> Bevy 的 LOD 运行期句柄（observer / thresholds / max_lod）。
    /// Some 时插入 [VoxelLodHandle]，运行期流式系统读它。
    pub voxel_lod: Option<Arc<Mutex<VoxelLodRuntime>>>,
    /// 地形装配模式：Eager（默认，启动时生成全部块）/ Streaming（只建空容器，
    /// 块由驻留 / 流式管线按请求加载）。
    ///
    /// 选 Streaming 时 CoreGame::build 会额外挂
    /// [crate::world::StreamingWorldPlugin]（驻留 + 世界区块 + 存档）；Eager 下
    /// 一个都不装，所以既有入口的行为完全不变。
    pub terrain_mode: TerrainMode,
    /// 世界存档根目录。Some 时启用存档层：SaveRoot 会让
    /// [crate::world::StreamingWorldPlugin] 追加引擎的 SavePlugin（建 SaveStore、
    /// 起后台存档 IO 线程）与 WorldSavePlugin（手动 SaveNow + 自动存档），
    /// 并在启动时按该目录读档。
    ///
    /// None 时一条存盘路径都不接：ChunkPersistence 保持 NoStore，
    /// 启动不读、运行不写，完全不碰磁盘（headless / 单测）。
    pub save_dir: Option<PathBuf>,
    /// 显式建档与打开要求可写的流式世界和独立的存档目录。
    pub slot_mode: WorldSlotMode,
    /// 内存软上限的运行期句柄（Godot 写、Bevy 读）。
    ///
    /// Some 时把 [MemorySoftLimitOverride] 插进 World，覆盖
    /// [game_engine::residency::ResidencyConfig::memory_soft_limit]；
    /// None 时行为与未加该字段前完全一致（沿用插件配置）。
    pub memory_soft_limit: Option<MemorySoftLimitHandle>,
    /// 静态数据表的跨线程句柄（Godot 写重载请求 / 读当前表；Bevy 在 tick 边界应用）。
    ///
    /// Some 时在 CoreGame.build 之前把它插进 World；[StaticDataPlugin]
    /// 会复用这个句柄发布启动表与后续重载，Godot 侧因此能看到同一份数据。
    pub object_tables: Option<ObjectTablesHandle>,
    /// 编译期 native mod 集合。默认 [`default_core_mods`]；Godot 入口无法从
    /// GDScript 构造 `dyn Mod`，需要注入 mod 时由 Rust 侧在启动前写入。
    pub mods: CoreMods,
    /// 参数覆盖（全 key `<mod_id>.<key>`）。在 mod `install` 之前解析校验；
    /// 世界参数随后在 `PostStartup` 冻结。默认空表。
    pub param_overrides: BTreeMap<String, i64>,
    /// 世界插件选择（注册表 id）。None = 默认 profile（default_plugin_selection）。
    /// Some 时空列表表示「一个可选插件都不装」，不是「用默认」；未知 id 在启动阶段
    /// 结构化失败（ModuleBuildFailure + bev_error），不会 panic。
    pub plugins: Option<Vec<String>>,
    /// 目录式 mod 包（已解析，见 [crate::package]）。
    ///
    /// 启动时按顺序转成 native mod 追加到 [Self::mods] 之后，参与同一套
    /// 拓扑排序 / 冲突校验 / 动作与表现表解析。默认空。
    pub packages: Vec<LoadedPackage>,
    /// Optional local UI snapshot sink. Consume only after this runner reports Started.
    pub active_mod_ui_tx: Option<Sender<Vec<ActiveModUi>>>,
    /// 只读打开：不推进玩法、不写盘（见 [crate::input::ReadOnlySession]）。
    ///
    /// true 时装配前插入 [ReadOnlySession]，默认插件选择换成
    /// [crate::world::readonly_plugin_selection]（剔除 gameplay / movement /
    /// death / camera / block_edit / prediction），存档层建只读路径，读档只做
    /// 结构校验。显式 [Self::plugins] 优先，不会自动加只读 profile。
    pub read_only: bool,
    /// 读档拒绝信息的跨线程句柄（Bevy 写、Godot 读）。
    ///
    /// Some 时插进 World：[WorldLoadRejectionHandle] 会被
    /// `bootstrap_streaming_world` 写入 `save.*` 拒绝详情，Godot 侧在
    /// [`BevyLifecycleMsg::Error`] 之后、甚至 `bev_stopped` 之后都能读同一份值。
    /// None 时拒绝只留在 World 的 [`crate::world::WorldLoadRejection`] 资源里
    /// （headless / 单测）。
    pub world_load_rejection: Option<WorldLoadRejectionHandle>,
    /// 运行期规则诊断的控制/快照句柄（Godot 写、Bevy 在 `Last` 同步）。
    ///
    /// None 时默认关闭：不插入 `RuleTrace`、不记录任何诊断条目。
    pub rule_trace: Option<RuleTraceHandle>,
}

impl Default for BevyBackendConfig {
    fn default() -> Self {
        Self {
            session_tables_tx: None,
            runner_hz: 60.0,
            fixed_hz: 60.0,
            enable_demo: true,
            perf_entity_count: None,
            terrain: None,
            terrain_perf: false,
            gameplay_test: false,
            voxel_viewer: false,
            voxel_lod: None,
            // 两个新开关都取「零变化」的默认值：旧入口不需要知道它们存在。
            terrain_mode: TerrainMode::Eager,
            save_dir: None,
            slot_mode: WorldSlotMode::Auto,
            memory_soft_limit: None,
            object_tables: None,
            mods: default_core_mods(),
            param_overrides: BTreeMap::new(),
            plugins: None,
            packages: Vec::new(),
            active_mod_ui_tx: None,
            read_only: false,
            world_load_rejection: None,
            rule_trace: None,
        }
    }
}

/// CoreGame + 可选 demo / perf / 体素地形的装饰模块。
///
/// 装配顺序：先插入 TerrainConfig / VoxelLodHandle / [TerrainMode] / [SaveRoot]，
/// 再 CoreGame.build_with_mods —— TerrainPlugin 在 build 时读 TerrainMode 决定生成策略，
/// StreamingWorldPlugin 在同一遍 build 里读 SaveRoot 决定是否接存档层；
/// 顺序反了两个资源都还是默认值（Eager / 不落盘），而且不会有任何报错。
struct CoreGameModule {
    create_rules: Option<RuleOptions>,
    fixed_step: Duration,
    session_tables_tx: Option<Sender<SessionTables>>,
    enable_demo: bool,
    perf_entity_count: Option<usize>,
    terrain: Option<TerrainConfig>,
    terrain_perf: bool,
    gameplay_test: bool,
    voxel_viewer: bool,
    voxel_lod: Option<Arc<Mutex<VoxelLodRuntime>>>,
    terrain_mode: TerrainMode,
    save_dir: Option<PathBuf>,
    slot_mode: WorldSlotMode,
    memory_soft_limit: Option<MemorySoftLimitHandle>,
    object_tables: Option<ObjectTablesHandle>,
    mods: CoreMods,
    param_overrides: BTreeMap<String, i64>,
    plugins: Option<Vec<String>>,
    packages: Vec<LoadedPackage>,
    active_mod_ui_tx: Option<Sender<Vec<ActiveModUi>>>,
    read_only: bool,
    world_load_rejection: Option<WorldLoadRejectionHandle>,
    rule_trace: Option<RuleTraceHandle>,
}

fn validate_slot_assembly(
    mode: WorldSlotMode,
    selection: &[&str],
    mods: &CoreMods,
    overrides: &BTreeMap<String, i64>,
    meta: Option<&game_engine::save::WorldMeta>,
    read_only: bool,
) -> Result<(), ModuleBuildFailure> {
    let entries = resolve_plugins_for_role(selection, host_module_role(read_only))
        .map_err(|e| slot_error(e.code(), e.to_string()))?;
    let ids: Vec<_> = entries.iter().map(|p| p.id).collect();
    let required = if mode == WorldSlotMode::Create {
        REQUIRED_WORLD_PLUGINS
    } else {
        &["streaming"][..]
    };
    if let Some(id) = required.iter().find(|id| !ids.contains(id)) {
        return Err(slot_error(
            "save.required_plugin",
            format!("缺少必需插件：{id}"),
        ));
    }
    if read_only {
        // 只读允许 mod / 插件 / 参数身份漂移；结构与必需插件仍严格校验。
        return Ok(());
    }
    let manifests = mods.manifests();
    if let Some(m) = meta {
        if ids.iter().copied().ne(m.plugins.iter().map(String::as_str)) {
            return Err(slot_error(
                "save.plugin_order_mismatch",
                "存档的插件装配顺序与当前注册表不一致",
            ));
        }
        for saved in &m.mods {
            let current = manifests.iter().find(|p| p.id == saved.id).ok_or_else(|| {
                slot_error(
                    "save.missing_mod",
                    format!("缺少存档所需 mod：{}", saved.id),
                )
            })?;
            if current.version != saved.version {
                return Err(slot_error(
                    "save.mod_version_mismatch",
                    format!(
                        "{} 需要版本 {}，已安装 {}",
                        saved.id, saved.version, current.version
                    ),
                ));
            }
        }
        if let Some(extra) = manifests
            .iter()
            .find(|p| !m.mods.iter().any(|s| s.id == p.id))
        {
            return Err(slot_error(
                "save.unexpected_mod",
                format!("存档未启用 {}", extra.id),
            ));
        }
    }
    let table = game_engine::modding::ParamTable::resolve(&manifests, overrides)
        .map_err(|e| slot_error("save.param", e.to_string()))?;
    if let Some(m) = meta {
        if table.world_values() != m.params {
            return Err(slot_error(
                "save.param",
                "存档参数键、类型或精度与当前 schema 不一致",
            ));
        }
    } else if let Some(key) = overrides.keys().find(|k| {
        table
            .get(k)
            .is_none_or(|entry| entry.spec.scope != game_engine::modding::ParamScope::World)
    }) {
        return Err(slot_error(
            "save.param",
            format!("不是可存档的世界参数：{key}"),
        ));
    }
    Ok(())
}

impl GameModule<CoreSpec> for CoreGameModule {
    fn build(&self, app: &mut App) {
        // runner 在 Started 前拦截失败资源，不能向 Godot 发布半装配的世界。
        if let Err(failure) = self.assemble_world(app) {
            if self.slot_mode != WorldSlotMode::Create && failure.code.starts_with("save.") {
                if let Some(handle) = &self.world_load_rejection {
                    handle.set(crate::world::WorldLoadRejection {
                        code: failure.code.clone(),
                        path: "load.meta".into(),
                        message: failure.message.clone(),
                    });
                }
            }
            app.insert_resource(failure);
        }
    }
}

/// 实际持有 `ClientBridge<CoreSpec>` 的宿主包装：装配成功后把字段单槽接入
/// `Last` 字段发布系统（本地/远端投影同步都在其前完成）。
struct FieldPublishModule {
    inner: CoreGameModule,
    slot: game_engine::bridge::FieldFrameSlot,
}

impl GameModule<CoreSpec> for FieldPublishModule {
    fn build(&self, app: &mut App) {
        self.inner.build(app);
        if !app.world().contains_resource::<ModuleBuildFailure>() {
            crate::presentation::field_publish::install_field_publish(app, self.slot.clone());
        }
    }
}

impl CoreGameModule {
    fn insert_startup_resources(&self, app: &mut App) {
        // 地形参数必须在 CoreGame（进而 GameVoxelPlugin / TerrainPlugin）之前插入才会被注册。
        let terrain = match (self.terrain, self.terrain_perf) {
            (Some(config), _) => Some(config),
            (None, true) => Some(TerrainConfig::default()),
            // 纯 demo 默认给极小地形（radius 0 / lod 0），debug 生成也快。
            (None, false) if self.enable_demo => Some(TerrainConfig::demo()),
            (None, false) => None,
        };
        if let Some(config) = terrain {
            app.insert_resource(config);
        }
        // LOD 句柄必须在 CoreGame.build 之前插入，terrain 运行期系统才会读到它。
        if let Some(handle) = &self.voxel_lod {
            app.insert_resource(VoxelLodHandle(handle.clone()));
        }
        // 装配顺序是硬约束：TerrainPlugin 在 build 时读 TerrainMode 决定注册哪套
        // 生成系统，StreamingWorldPlugin 在同一遍 build 里读 SaveRoot 决定是否接
        // 存档层；两者都由 CoreGame.build 装配，所以这两个资源必须**先**插入。
        // 顺序反了不会报错，只会被静默当成默认值（Eager / 不落盘）。
        app.insert_resource(self.terrain_mode);
        if let Some(dir) = &self.save_dir {
            app.insert_resource(SaveRoot(dir.clone()));
        }
        // 内存软上限覆盖：与 VoxelLodHandle 同一模式（Godot 主线程写共享句柄）。
        if let Some(handle) = &self.memory_soft_limit {
            app.insert_resource(MemorySoftLimitOverride::from_handle(handle.clone()));
        }
        // 静态表句柄必须早于 CoreGame.build：StaticDataPlugin 的 init_resource
        // 不会覆盖已有资源，启动表会直接发布进 Godot 持有的这份句柄。
        if let Some(handle) = &self.object_tables {
            app.insert_resource(handle.clone());
        }
        // 拒绝句柄必须早于 CoreGame.build：bootstrap_streaming_world 在 Startup
        // 里就要写它，晚于 build 插入就赶不上这一帧。
        if let Some(handle) = &self.world_load_rejection {
            app.insert_resource(handle.clone());
        }
        // 诊断控制/快照句柄必须在 CoreGame.build 之前插入：trace::install 注册的
        // Last 同步系统会读取它，默认关闭时不创建 RuleTrace。
        if let Some(handle) = &self.rule_trace {
            app.insert_resource(handle.clone());
        }
        // 只读资源必须早于 CoreGame.build：InputPlugin 在 build 时看它决定是否
        // 注册输入链，StreamingWorldPlugin 在 build 时看它决定读档模式与只读路径。
        if self.read_only {
            app.insert_resource(crate::input::ReadOnlySession);
        }
        // 仅 dev 流式入口允许相机请求远端地形并在就绪后移动测试玩家。
        // 正式存档和只读视图的相机不控制任何玩家。
        if self.slot_mode == WorldSlotMode::Auto
            && !self.read_only
            && self.terrain_mode == TerrainMode::Streaming
            && self.voxel_viewer
            && !self.enable_demo
            && !self.gameplay_test
        {
            app.insert_resource(ObserverDrivenStreamingPlayer);
        }
    }

    fn assemble_world(&self, app: &mut App) -> Result<(), ModuleBuildFailure> {
        if self.create_rules.is_some() && self.slot_mode != WorldSlotMode::Create {
            return Err(slot_error("save.invalid_slot", "生存建档只允许显式 Create"));
        }
        if self.read_only && self.slot_mode == WorldSlotMode::Create {
            return Err(slot_error("save.invalid_slot", "只读模式不能创建存档"));
        }
        let (meta, mut frozen) = match self.prepare_slot()? {
            Some((meta, frozen)) => (Some(meta), frozen),
            None => (None, None),
        };
        let revision = match &meta {
            Some(meta) => Some(
                crate::world::save::SlotRevision::of(meta, frozen.as_ref())
                    .map_err(|error| slot_error(error.kind().code(), error.to_string()))?,
            ),
            None if self.slot_mode == WorldSlotMode::Create => {
                Some(crate::world::save::SlotRevision::default())
            }
            None => None,
        };
        let resume_spawn = frozen
            .as_mut()
            .map(crate::world::save::take_viewer_spawn)
            .transpose()
            .map_err(|e| slot_error("save.viewer_spawn", e.to_string()))?
            .unwrap_or(false);
        if resume_spawn && (!self.voxel_viewer || !cfg!(feature = "physics")) {
            return Err(slot_error(
                "save.viewer_spawn",
                "未完成的玩家出生请求需要体素视图和物理支持",
            ));
        }
        let plugins = meta
            .as_ref()
            .map(|m| m.plugins.as_slice())
            .or(self.plugins.as_deref());
        let selection = if self.read_only {
            match meta.as_ref() {
                Some(meta) => {
                    // 只读查看旧存档时裁剪存档里当前角色不允许的模块与未知 id；
                    // 这是存档兼容路径，正常显式配置仍按角色解析拒绝。
                    let mut saved: Vec<&str> = meta
                        .plugins
                        .iter()
                        .map(String::as_str)
                        .filter(|id| {
                            PLUGIN_REGISTRY.iter().any(|entry| {
                                entry.id == *id && entry.roles.contains(&ModuleRole::ReadOnly)
                            })
                        })
                        .collect();
                    if saved.is_empty() {
                        saved = crate::world::readonly_plugin_selection();
                    } else if !saved.contains(&"streaming") {
                        // 只读视图仍必须能流式装载世界；保留干净的基础只读 profile。
                        let mut merged = crate::world::readonly_plugin_selection();
                        for &id in &saved {
                            if !merged.contains(&id) {
                                merged.push(id);
                            }
                        }
                        saved = merged;
                    }
                    intern_plugin_selection(
                        &saved.iter().map(|id| (*id).to_string()).collect::<Vec<_>>(),
                    )
                    .map_err(|error| slot_error(error.code(), error.to_string()))?
                }
                None => match self.plugins.as_deref() {
                    Some(ids) => intern_plugin_selection(ids)
                        .map_err(|error| slot_error(error.code(), error.to_string()))?,
                    None => crate::world::readonly_plugin_selection(),
                },
            }
        } else {
            match plugins {
                None => default_plugin_selection(),
                Some(ids) => intern_plugin_selection(ids)
                    .map_err(|error| slot_error(error.code(), error.to_string()))?,
            }
        };
        let packages: Vec<_> = self
            .packages
            .iter()
            .filter(|pkg| {
                meta.as_ref()
                    .is_none_or(|m| m.mods.iter().any(|saved| saved.id == pkg.id()))
            })
            .collect();
        // 目录式包追加在编译期 mod 之后：两者共享同一套拓扑排序与冲突校验。
        // `to_mod` 会 leak 清单与补丁文本（启动一次，进程生命周期）。
        let mut mods = self.mods.clone();
        for package in &packages {
            mods = mods.push(package.to_mod::<CoreSpec>());
        }
        let mut overrides = &self.param_overrides;
        let mut saved_values: BTreeMap<String, i64>;
        if let Some(m) = &meta {
            saved_values = m.params.iter().map(|p| (p.key.clone(), p.value)).collect();
            if self.read_only {
                // 只读允许参数漂移：丢弃当前 schema 不认识的存档覆盖，剩余差异进 diff。
                let manifests = mods.manifests();
                saved_values.retain(|key: &String, value: &mut i64| {
                    let mut single = BTreeMap::new();
                    single.insert(key.clone(), *value);
                    game_engine::modding::ParamTable::resolve(&manifests, &single).is_ok()
                });
            }
            overrides = &saved_values;
        }
        if self.slot_mode != WorldSlotMode::Auto || meta.is_some() {
            validate_slot_assembly(
                self.slot_mode,
                &selection,
                &mods,
                overrides,
                meta.as_ref(),
                self.read_only,
            )?;
        }
        // 正式新建可写世界一律冻结规则与系统图，即使未开启饥饿：
        // - 常规入口（create_bevy_world / run_bevy_backend 的 Create）默认饥饿关闭；
        // - 显式生存入口或带 --options 的入口沿用调用方给出的最终值；
        // - 无 gameplay/death 的裁剪 profile 仍保持无规则，旧 Auto/兼容入口不变。
        let implicit_rules = self.create_rules.is_none()
            && self.slot_mode == WorldSlotMode::Create
            && !self.read_only
            && profile_supports_rules(&selection);
        let effective_create_rules = self
            .create_rules
            .or_else(|| implicit_rules.then(|| RuleOptions::survival(false)));
        let builder = CoreGameBuilder::new(mods, overrides)
            .profile(&selection)
            .read_only(self.read_only);
        let prepared = if let Some(archive) = &frozen {
            let (prepared, step) = builder
                .prepare_frozen(archive)
                .map_err(|error| slot_error("save.rule_definition", error.to_string()))?;
            // 引擎在模块安装之后按 EngineConfig 设置 Time<Fixed>。
            // 不能靠在这里插入 Time 资源覆盖启动配置。
            if !self.read_only && step != self.fixed_step {
                return Err(slot_error(
                    "save.fixed_step_mismatch",
                    format!("存档步长 {step:?} 与启动配置 {:?} 不一致", self.fixed_step),
                ));
            }
            if self.read_only {
                if let Some(saved) = &meta {
                    crate::rules::RuleCheckpoint::preflight_read_only(
                        archive,
                        saved.world_tick,
                        saved.next_stable_entity_id,
                    )
                    .map_err(|error| slot_error("save.payload", error))?;
                }
            }
            prepared
        } else {
            let builder = if let Some(options) = effective_create_rules {
                builder.offline_rule_options(options)
            } else {
                builder
            };
            builder
                .try_prepare()
                .map_err(|error| slot_error(error.code(), error.to_string()))?
        };
        if !self.read_only {
            if let Some(saved) = &meta {
                let mut actions = prepared.definition().tables().actions().table().to_vec();
                actions.sort_by_key(|a| a.name);
                if actions.len() != saved.actions.len() {
                    return Err(slot_error(
                        "save.action_count_mismatch",
                        "存档动作数量不一致",
                    ));
                }
                for (a, b) in actions.iter().zip(&saved.actions) {
                    if (a.name, a.action.0, a.channel_bit)
                        != (b.name.as_str(), b.action, b.channel_bit)
                    {
                        return Err(slot_error(
                            "save.action_table_mismatch",
                            format!("存档动作不一致：{}", b.name),
                        ));
                    }
                }
            }
        }
        if self.slot_mode == WorldSlotMode::Create {
            let root = self
                .save_dir
                .as_deref()
                .expect("explicit mode checked above");
            create_slot_dir(root)?;
        }
        self.insert_startup_resources(app);
        if let Some(revision) = revision {
            app.insert_resource(revision);
        }
        if resume_spawn
            || (effective_create_rules.is_some() && self.voxel_viewer && cfg!(feature = "physics"))
        {
            app.insert_resource(crate::world::save::PendingViewerSpawn);
        }
        if effective_create_rules.is_some() || frozen.is_some() {
            app.insert_resource(RuleSaveSession(frozen));
        }
        if let Some(saved) = &meta {
            app.insert_resource(WorldSlotMode::Open);
            if let Some(mut config) = app.world_mut().get_resource_mut::<TerrainConfig>() {
                config.seed = saved.seed;
            }
        } else if self.slot_mode == WorldSlotMode::Create {
            app.insert_resource(self.slot_mode);
        }
        #[cfg(feature = "scripting")]
        insert_script_sources(app, &packages);
        prepared.install(app);
        self.publish_and_install_extras(app, &packages);
        Ok(())
    }

    fn prepare_slot(&self) -> Result<Option<(WorldMeta, Option<FrozenWorld>)>, ModuleBuildFailure> {
        if self.read_only && self.slot_mode == WorldSlotMode::Create {
            return Err(slot_error("save.invalid_slot", "只读模式不能创建存档"));
        }
        let Some(root) = self
            .save_dir
            .as_deref()
            .filter(|_| self.terrain_mode == TerrainMode::Streaming)
        else {
            return if self.slot_mode == WorldSlotMode::Auto {
                Ok(None)
            } else {
                Err(slot_error(
                    "save.invalid_slot",
                    "显式存档操作需要流式世界路径",
                ))
            };
        };
        if self.slot_mode == WorldSlotMode::Create {
            return Ok(None);
        }
        let paths = SavePaths::read_only(root);
        match read_world_meta_with_frozen(&paths) {
            Ok(Some((meta, frozen))) => {
                if !self.read_only && frozen.is_none() {
                    crate::world::load::require_writable_meta(&paths, &meta)
                        .map_err(|err| slot_error(err.kind().code(), err.to_string()))?;
                }
                Ok(Some((meta, frozen)))
            }
            Ok(None) if self.slot_mode == WorldSlotMode::Open => Err(slot_error(
                "save.not_found",
                format!("存档不存在：{}", root.display()),
            )),
            Ok(None) => Ok(None),
            // 保留普通 Auto 的旧恢复策略；可识别的 v1 和冻结档均不得降级新建。
            Err(err)
                if self.slot_mode == WorldSlotMode::Auto
                    && !self.read_only
                    && !err.kind().is_world_rejection()
                    && !has_world_header(&paths, |v| v == 1 || v >= 3) =>
            {
                Ok(None)
            }
            Err(err) => Err(slot_error(err.kind().code(), err.to_string())),
        }
    }

    fn publish_and_install_extras(&self, app: &mut App, packages: &[&LoadedPackage]) {
        if let Some(tx) = &self.session_tables_tx {
            let _ = tx.try_send(app.world().resource::<GameDefinition>().tables().clone());
        }
        if self.terrain_perf {
            let config = *app.world().resource::<TerrainConfig>();
            app.add_plugins(crate::dev::perf::VoxelPerfPlugin::new(config));
        }
        if self.voxel_viewer {
            // 体素视图负责请求玩家出生；只读时只创建观察视图。
            #[cfg(feature = "physics")]
            app.add_plugins(crate::dev::voxel_viewer::VoxelViewerPlugin);
        } else if self.gameplay_test {
            // 测试场景自带平台 / 玩家 / 相机，不再叠加 demo 或性能实体。
            #[cfg(feature = "physics")]
            app.add_plugins(crate::dev::gameplay_test::GameplayTestPlugin);
        } else if let Some(perf_entity_count) = self.perf_entity_count {
            app.add_plugins(crate::dev::perf::PerfDemoPlugin {
                entity_count: perf_entity_count,
            });
        } else if self.enable_demo {
            app.add_plugins(DemoPlugin);
        }
        if let Some(tx) = &self.active_mod_ui_tx {
            // Only stage here. The first app update still has to accept/initialize the world.
            let _ = tx.try_send(collect_active_mod_ui(packages));
        }
    }
}

#[cfg(feature = "scripting")]
fn insert_script_sources(app: &mut App, packages: &[&LoadedPackage]) {
    // mod 包里的 Lua 脚本：先转成内存源，ScriptingPlugin 在 Startup 载入。
    // 插件没被选中时这个资源只是闲置，不会拉起 BMS。
    let mut sources = crate::scripting::ScriptSources::default();
    for package in packages {
        for script in &package.scripts {
            sources.push(
                format!("{}/{}", package.id(), script.path),
                script.source.clone(),
            );
        }
    }
    app.insert_resource(sources);
}

/// 校验 Create 目标尚不存在并准备父目录；最终 root 由首次发布阶段的 rename
/// 原子创建。这样首次保存失败不会提前留下空槽，也不会碰已有槽。
fn create_slot_dir(root: &std::path::Path) -> Result<(), ModuleBuildFailure> {
    let exists = root.try_exists().map_err(|err| {
        slot_error(
            "save.io",
            format!("无法检查存档路径 {}：{err}", root.display()),
        )
    })?;
    if exists {
        return Err(slot_error(
            "save.slot_exists",
            format!("存档已存在：{}", root.display()),
        ));
    }
    let Some(parent) = root.parent() else {
        return Err(slot_error("save.io", "无效的存档路径"));
    };
    std::fs::create_dir_all(parent).map_err(|err| {
        slot_error(
            "save.io",
            format!("无法准备存档父目录 {}：{err}", parent.display()),
        )
    })
}

/// 后台 Bevy App 的主入口函数，由 godot-client-ext/src/bevy_runtime_node.rs 在新线程中调用。
pub fn run_bevy_backend(
    ctrl_rx: Receiver<BevyControlMsg>,
    life_tx: Sender<FromBevy>,
    session: u64,
    config: BevyBackendConfig,
    bridge: ClientBridge,
) {
    run_backend(ctrl_rx, life_tx, session, config, bridge, None);
}

/// Rust 宿主显式创建生存规则档。要求可写的 Streaming + Create；
/// 重开时直接调用原有 `run_bevy_backend`，由存档选择程序和图。
pub fn run_bevy_backend_with_survival(
    ctrl_rx: Receiver<BevyControlMsg>,
    life_tx: Sender<FromBevy>,
    session: u64,
    config: BevyBackendConfig,
    bridge: ClientBridge,
) {
    run_bevy_backend_with_rule_options(
        ctrl_rx,
        life_tx,
        session,
        config,
        bridge,
        RuleOptions::survival(true),
    );
}

/// 只接受新建档选项；重开世界时由冻结程序恢复，禁止追加覆盖。
pub fn run_bevy_backend_with_rule_options(
    ctrl_rx: Receiver<BevyControlMsg>,
    life_tx: Sender<FromBevy>,
    session: u64,
    config: BevyBackendConfig,
    bridge: ClientBridge,
    options: RuleOptions,
) {
    run_backend(ctrl_rx, life_tx, session, config, bridge, Some(options));
}

fn run_backend(
    ctrl_rx: Receiver<BevyControlMsg>,
    life_tx: Sender<FromBevy>,
    session: u64,
    config: BevyBackendConfig,
    bridge: ClientBridge,
    create_rules: Option<RuleOptions>,
) {
    let Some(fixed_step) = Duration::try_from_secs_f64(config.fixed_hz.recip())
        .ok()
        .filter(|dt| !dt.is_zero())
    else {
        for payload in [
            BevyLifecycleMsg::Error {
                code: "backend.fixed_hz".into(),
                message: "固定步频无效".into(),
            },
            BevyLifecycleMsg::Stopped(1),
        ] {
            let _ = life_tx.send(FromBevy { session, payload });
        }
        return;
    };
    let field_slot = bridge.field_frame_slot();
    let _ = backend::run_headless::<CoreSpec, _>(
        EngineConfig {
            runner_hz: config.runner_hz,
            fixed_hz: config.fixed_hz,
        },
        FieldPublishModule {
            inner: CoreGameModule {
                create_rules,
                fixed_step,
                session_tables_tx: config.session_tables_tx,
                enable_demo: config.enable_demo,
                perf_entity_count: config.perf_entity_count,
                terrain: config.terrain,
                terrain_perf: config.terrain_perf,
                gameplay_test: config.gameplay_test,
                voxel_viewer: config.voxel_viewer,
                voxel_lod: config.voxel_lod,
                terrain_mode: config.terrain_mode,
                save_dir: config.save_dir,
                slot_mode: config.slot_mode,
                memory_soft_limit: config.memory_soft_limit,
                object_tables: config.object_tables,
                mods: config.mods,
                param_overrides: config.param_overrides,
                plugins: config.plugins,
                packages: config.packages,
                active_mod_ui_tx: config.active_mod_ui_tx,
                read_only: config.read_only,
                world_load_rejection: config.world_load_rejection,
                rule_trace: config.rule_trace,
            },
            slot: field_slot,
        },
        bridge,
        ctrl_rx,
        life_tx,
        session,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::{resolve_plugins, ActivePlugins};
    use game_engine::modding::{Mod, ModManifest, ParamScope, ParamSpec, ParamTable, ParamType};
    use std::time::Duration;

    /// 只关心装配顺序：其它装饰字段全关，避免把 demo / perf / 观察者一起拉起来。
    fn module(terrain_mode: TerrainMode, save_dir: Option<PathBuf>) -> CoreGameModule {
        CoreGameModule {
            create_rules: None,
            fixed_step: Time::<Fixed>::from_hz(60.0).timestep(),
            session_tables_tx: None,
            enable_demo: false,
            perf_entity_count: None,
            terrain: Some(TerrainConfig::default()),
            terrain_perf: false,
            gameplay_test: false,
            voxel_viewer: false,
            voxel_lod: None,
            terrain_mode,
            save_dir,
            slot_mode: WorldSlotMode::Auto,
            memory_soft_limit: None,
            object_tables: None,
            mods: default_core_mods(),
            param_overrides: BTreeMap::new(),
            plugins: None,
            packages: Vec::new(),
            active_mod_ui_tx: None,
            read_only: false,
            world_load_rejection: None,
            rule_trace: None,
        }
    }

    static BACKEND_PARAM: ModManifest = ModManifest {
        id: "test:backend",
        version: 1,
        engine_api: 1,
        load_after: &[],
        load_after_optional: &[],
        conflicts: &[],
        exclusive_groups: &[],
        params: &[ParamSpec {
            key: "radius",
            ty: ParamType::Int {
                min: 1,
                max: 16,
                step: 1,
            },
            default: 4,
            scope: ParamScope::World,
            group: "test",
            visible_if: None,
        }],
        actions: &[],
        presentation: &[],
    };

    struct BackendParamMod;

    impl Mod<CoreSpec> for BackendParamMod {
        fn manifest(&self) -> &'static ModManifest {
            &BACKEND_PARAM
        }
    }

    /// 后端配置必须真的把 mod 集合与参数覆盖送进 CoreGame 装配，
    /// 而不是只把字段存下来。
    #[test]
    fn backend_module_applies_mods_and_param_overrides() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(Time::<Fixed>::from_hz(60.0));
        app.insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
            Duration::from_millis(20),
        ));

        let mut module = module(TerrainMode::Eager, None);
        module.mods = CoreMods::new().push(BackendParamMod);
        module
            .param_overrides
            .insert("test:backend.radius".to_string(), 9);
        module.build(&mut app);

        assert_eq!(
            app.world()
                .resource::<ParamTable>()
                .get_mod("test:backend", "radius")
                .unwrap()
                .value,
            9,
            "BevyBackendConfig 的 mods / param_overrides 必须进入 ParamTable"
        );
    }

    fn survival_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "survival-slot-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn save_tree(root: &std::path::Path) -> Vec<(PathBuf, Vec<u8>)> {
        fn walk(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
            for entry in std::fs::read_dir(dir).expect("读存档目录") {
                let path = entry.expect("读目录项").path();
                if path.is_dir() {
                    walk(root, &path, out);
                } else {
                    let relative = path.strip_prefix(root).expect("在存档根下").to_path_buf();
                    out.push((relative, std::fs::read(&path).expect("读文件")));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    #[test]
    fn v1_open_and_auto_only_allow_readonly_viewing() {
        use crate::world::streaming::WorldLoadReport;

        let root = survival_path();
        std::fs::create_dir_all(&root).unwrap();
        let main = root.join("world.meta");
        let v1 = crate::world::load::empty_v1_meta();
        std::fs::write(&main, &v1).unwrap();
        let original = save_tree(&root);
        assert_eq!(
            read_creation_config(&root).unwrap_err().code,
            "save.unsupported"
        );
        assert_eq!(save_tree(&root), original);
        for mode in [WorldSlotMode::Open, WorldSlotMode::Auto] {
            let mut open = module(TerrainMode::Streaming, Some(root.clone()));
            open.slot_mode = mode;
            let mut candidate = assembly_app();
            open.build(&mut candidate);
            let failure = candidate.world().resource::<ModuleBuildFailure>();
            assert_eq!(failure.code, "save.unsupported");
            assert!(failure.message.contains("只读"));
            assert!(!candidate
                .world()
                .contains_resource::<game_engine::save::SaveStore>());
            drop(candidate);
            assert_eq!(save_tree(&root), original);

            open.read_only = true;
            let mut viewer = assembly_app();
            open.build(&mut viewer);
            assert_eq!(viewer.world().get_resource::<ModuleBuildFailure>(), None);
            viewer.finish();
            viewer.cleanup();
            viewer.update();
            assert!(
                viewer
                    .world()
                    .resource::<WorldLoadReport>()
                    .loaded_from_save
            );
            assert_eq!(viewer.world().resource::<crate::world::WorldSeed>().0, 42);
            assert!(!viewer.world().contains_resource::<crate::rules::RuleTick>());
            drop(viewer);
            assert_eq!(save_tree(&root), original);
        }
        std::fs::write(&main, &v1[..10]).unwrap();
        let auto = module(TerrainMode::Streaming, Some(root.clone()));
        assert!(auto.prepare_slot().is_err());
        assert_eq!(std::fs::read(&main).unwrap(), &v1[..10]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn readonly_v3_filters_simulation_plugins_never_advances_or_writes() {
        use crate::input::ReadOnlySession;
        use crate::privacy::ExactHealth;
        use crate::rules::{Deaths, Hunger, PreparedRules, RuleTick};
        use crate::world::save_plugin::{SaveNow, WorldSaveConfig, WorldSaveStatus};
        use crate::world::streaming::WorldLoadReport;
        use game_engine::backend::BackendShutdown;
        use game_engine::save::SaveStore;

        let root = survival_path();
        let mut create = module(TerrainMode::Streaming, Some(root.clone()));
        create.slot_mode = WorldSlotMode::Create;
        create.create_rules = Some(RuleOptions::survival(true));
        let mut app = assembly_app();
        app.insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
            Duration::ZERO,
        ));
        create.build(&mut app);
        assert_eq!(app.world().get_resource::<ModuleBuildFailure>(), None);
        let id = app
            .world_mut()
            .resource_mut::<game_engine::identity::StableIdAllocator>()
            .allocate();
        app.world_mut().spawn((
            id,
            ExactHealth::full(10),
            Hunger::new(0, 10).unwrap(),
            Transform::default(),
        ));
        app.finish();
        app.cleanup();
        app.update();
        assert_eq!(app.world().get_resource::<ModuleBuildFailure>(), None);
        let (_, frozen) = read_slot(&root).unwrap();
        assert!(frozen.is_some(), "Create 必须写出 v3 冻结段");
        drop(app);
        let files_before = save_tree(&root);

        for mode in [WorldSlotMode::Open, WorldSlotMode::Auto] {
            let mut open = module(TerrainMode::Streaming, Some(root.clone()));
            open.slot_mode = mode;
            open.read_only = true;
            let mut candidate = assembly_app();
            candidate.insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
                Duration::ZERO,
            ));
            candidate.insert_resource(WorldSaveConfig {
                autosave_interval_ticks: Some(1),
            });
            open.build(&mut candidate);
            assert_eq!(candidate.world().get_resource::<ModuleBuildFailure>(), None);
            assert!(candidate.world().contains_resource::<ReadOnlySession>());
            let active = candidate.world().resource::<ActivePlugins>();
            for excluded in crate::world::readonly_excluded_plugins() {
                assert!(
                    !active.ids().contains(excluded),
                    "只读 profile 不得装 {excluded}"
                );
            }
            assert!(
                candidate.world().contains_resource::<PreparedRules>(),
                "PreparedRules 可留作只读校验数据"
            );
            assert!(
                !candidate.world().contains_resource::<RuleTick>(),
                "只读不得安装规则推进运行时"
            );
            assert!(
                !candidate.world().contains_resource::<Deaths>(),
                "只读不得安装死亡系统资源"
            );
            candidate.finish();
            candidate.cleanup();
            candidate.update();
            assert_eq!(candidate.world().get_resource::<ModuleBuildFailure>(), None);
            assert!(
                candidate
                    .world()
                    .resource::<WorldLoadReport>()
                    .loaded_from_save
            );
            let entity = candidate
                .world()
                .resource::<game_engine::identity::StableEntityIndex>()
                .entity(id)
                .expect("冻结主体恢复");
            assert_eq!(
                candidate
                    .world()
                    .get::<ExactHealth>(entity)
                    .unwrap()
                    .current,
                10
            );
            for _ in 0..200 {
                candidate.world_mut().run_schedule(FixedUpdate);
                candidate.world_mut().run_schedule(FixedLast);
            }
            assert_eq!(
                candidate
                    .world()
                    .get::<ExactHealth>(entity)
                    .unwrap()
                    .current,
                10,
                "只读固定帧不得推进饥饿/规则/伤害"
            );
            assert!(!candidate.world().contains_resource::<RuleTick>());
            {
                let world = candidate.world_mut();
                assert!(world
                    .query::<&game_engine::actor::ActorInstance>()
                    .iter(world)
                    .next()
                    .is_none());
            }
            candidate.world_mut().write_message(SaveNow);
            candidate.world_mut().run_schedule(FixedUpdate);
            candidate.world_mut().run_schedule(FixedLast);
            candidate.world_mut().insert_resource(BackendShutdown);
            candidate.update();
            let status = candidate.world().resource::<WorldSaveStatus>();
            assert_eq!(status.saves, 0, "只读手动/自动/退出保存都必须拒绝");
            assert_eq!(save_tree(&root), files_before, "只读不得改档或新增文件");
            if candidate.world().contains_resource::<SaveStore>() {
                candidate
                    .world_mut()
                    .resource_mut::<SaveStore>()
                    .shutdown_worker();
            }
            drop(candidate);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn readonly_auto_without_save_and_create_are_rejected_without_writes() {
        let root = survival_path();
        let mut auto = module(TerrainMode::Streaming, Some(root.clone()));
        auto.slot_mode = WorldSlotMode::Auto;
        auto.read_only = true;
        let mut app = assembly_app();
        auto.build(&mut app);
        assert_eq!(app.world().get_resource::<ModuleBuildFailure>(), None);
        app.finish();
        app.cleanup();
        app.update();
        assert!(!app.world().contains_resource::<ModuleBuildFailure>());
        assert!(
            !app.world()
                .resource::<crate::world::streaming::WorldLoadReport>()
                .loaded_from_save
        );
        assert!(!root.exists(), "只读 Auto 无档不得创建目录或文件");
        if app
            .world()
            .contains_resource::<game_engine::save::SaveStore>()
        {
            app.world_mut()
                .resource_mut::<game_engine::save::SaveStore>()
                .shutdown_worker();
        }
        drop(app);

        let mut create = module(TerrainMode::Streaming, Some(root.clone()));
        create.slot_mode = WorldSlotMode::Create;
        create.read_only = true;
        let mut app = assembly_app();
        create.build(&mut app);
        assert_eq!(
            app.world().resource::<ModuleBuildFailure>().code,
            "save.invalid_slot",
            "显式 Create + read_only 必须拒绝"
        );
        assert!(!root.exists());
    }

    #[test]
    fn readonly_open_and_auto_reject_corrupt_or_changed_slot_without_overwrite() {
        use crate::world::save_plugin::WorldSaveStatus;

        let root = survival_path();
        let mut create = module(TerrainMode::Streaming, Some(root.clone()));
        create.slot_mode = WorldSlotMode::Create;
        create.create_rules = Some(RuleOptions::survival(true));
        let mut app = assembly_app();
        app.insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
            Duration::ZERO,
        ));
        create.build(&mut app);
        assert_eq!(app.world().get_resource::<ModuleBuildFailure>(), None);
        app.finish();
        app.cleanup();
        app.update();
        drop(app);
        let meta_path = root.join("world.meta");
        let original = std::fs::read(&meta_path).unwrap();
        let bad = &original[..10];
        std::fs::write(&meta_path, bad).unwrap();
        for mode in [WorldSlotMode::Open, WorldSlotMode::Auto] {
            let mut open = module(TerrainMode::Streaming, Some(root.clone()));
            open.slot_mode = mode;
            open.read_only = true;
            let mut candidate = assembly_app();
            open.build(&mut candidate);
            assert!(
                candidate.world().contains_resource::<ModuleBuildFailure>(),
                "只读 {mode:?} 坏档必须拒绝而不是降级"
            );
            assert!(!candidate.world().contains_resource::<RuleSaveSession>());
            assert_eq!(std::fs::read(&meta_path).unwrap(), bad);
        }

        std::fs::write(&meta_path, &original).unwrap();
        let mut open = module(TerrainMode::Streaming, Some(root.clone()));
        open.slot_mode = WorldSlotMode::Open;
        open.read_only = true;
        let mut candidate = assembly_app();
        candidate.insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
            Duration::ZERO,
        ));
        open.build(&mut candidate);
        assert_eq!(candidate.world().get_resource::<ModuleBuildFailure>(), None);
        // 预检之后外部改档：SlotRevision 必须拒绝并保留磁盘现状。
        let (mut meta, frozen) = read_slot(&root).unwrap();
        meta.seed ^= 1;
        game_engine::save::write_world_meta_with_frozen(
            &SavePaths::new(&root),
            &meta,
            frozen.as_ref(),
        )
        .unwrap();
        let changed = save_tree(&root);
        candidate.finish();
        candidate.cleanup();
        candidate.update();
        assert!(candidate
            .world()
            .contains_resource::<crate::world::save::SaveBlocked>());
        assert!(candidate
            .world()
            .contains_resource::<crate::world::WorldLoadRejection>());
        assert_eq!(candidate.world().resource::<WorldSaveStatus>().saves, 0);
        assert_eq!(save_tree(&root), changed, "元数据变更拒绝不得覆盖外部写入");
        if let Some(mut store) = candidate
            .world_mut()
            .get_resource_mut::<game_engine::save::SaveStore>()
        {
            store.shutdown_worker();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_fixed_rate_never_starts_or_creates_a_slot() {
        let path = survival_path();
        for fixed_hz in [0.0, -1.0, f64::NAN, f64::INFINITY, 1.0e20] {
            let (_ctrl, rx) = crossbeam_channel::unbounded();
            let (tx, events) = crossbeam_channel::unbounded();
            run_bevy_backend_with_survival(
                rx,
                tx,
                1,
                BevyBackendConfig {
                    fixed_hz,
                    slot_mode: WorldSlotMode::Create,
                    terrain_mode: TerrainMode::Streaming,
                    save_dir: Some(path.clone()),
                    ..Default::default()
                },
                ClientBridge::with_semantics(
                    1,
                    crate::presentation::semantics::SemanticRegistry::new(),
                ),
            );
            assert!(matches!(events.try_recv().unwrap().payload,
                BevyLifecycleMsg::Error { code, .. } if code == "backend.fixed_hz"));
            assert!(matches!(
                events.try_recv().unwrap().payload,
                BevyLifecycleMsg::Stopped(1)
            ));
            assert!(!path.exists());
        }
    }

    #[test]
    fn survival_creation_requires_explicit_writable_slot_and_death_before_install() {
        let path = survival_path();
        let mut create = module(TerrainMode::Streaming, Some(path.clone()));
        create.create_rules = Some(RuleOptions::survival(true));
        create.plugins = Some(
            REQUIRED_WORLD_PLUGINS
                .iter()
                .map(|s| s.to_string())
                .collect(),
        );
        for (mode, read_only, code) in [
            (WorldSlotMode::Auto, false, "save.invalid_slot"),
            (WorldSlotMode::Open, false, "save.invalid_slot"),
            (WorldSlotMode::Create, true, "save.invalid_slot"),
            (WorldSlotMode::Create, false, "R005_MISSING_BINDING"),
        ] {
            create.slot_mode = mode;
            create.read_only = read_only;
            let mut app = assembly_app();
            create.build(&mut app);
            assert_eq!(app.world().resource::<ModuleBuildFailure>().code, code);
            assert!(!app.world().contains_resource::<RuleSaveSession>());
            assert!(!app.world().contains_resource::<GameDefinition>());
            assert!(!path.exists());
        }
    }

    #[test]
    fn survival_slot_preloads_the_same_program_in_open_and_auto() {
        use crate::rules::{PreparedRules, SurvivalDefaults};
        use game_engine::save::write_world_meta_with_frozen;
        let root = survival_path();
        let mut create = module(TerrainMode::Streaming, Some(root.clone()));
        create.slot_mode = WorldSlotMode::Create;
        let options = RuleOptions {
            survival: Some(true),
            interval_ticks: Some(31),
            damage_amount: Some(7),
        };
        create.create_rules = Some(options);
        let mut app = assembly_app();
        create.build(&mut app);
        assert_eq!(app.world().get_resource::<ModuleBuildFailure>(), None);
        assert!(app.world().resource::<RuleSaveSession>().0.is_none());
        assert!(app.world().contains_resource::<SurvivalDefaults>());
        let rules = app.world().resource::<PreparedRules>().fingerprint();
        let preview = crate::rules::source::with_options(&[], options).unwrap();
        assert_eq!(rules, preview.into_prepared().fingerprint());
        assert_ne!(rules, PreparedRules::builtin(true).unwrap().fingerprint());
        app.finish();
        app.cleanup();
        app.update();
        drop(app);
        let (meta, frozen) = read_slot(&root).unwrap();
        let mut archive = frozen.expect("首存必须包含规则和调度图");
        assert_eq!(read_slot_meta(&root).unwrap(), meta);
        let before = save_tree(&root);
        assert_eq!(
            read_creation_config(&root).unwrap(),
            (meta.clone(), Some(options))
        );
        assert_eq!(save_tree(&root), before);
        for mode in [WorldSlotMode::Open, WorldSlotMode::Auto] {
            let mut open = module(TerrainMode::Streaming, Some(root.clone()));
            open.slot_mode = mode;
            open.plugins = Some(vec!["bogus".into()]);
            let mut candidate = assembly_app();
            open.build(&mut candidate);
            assert_eq!(candidate.world().get_resource::<ModuleBuildFailure>(), None);
            assert_eq!(
                candidate.world().resource::<RuleSaveSession>().0.as_ref(),
                Some(&archive)
            );
            assert_eq!(
                candidate.world().resource::<PreparedRules>().fingerprint(),
                rules
            );
            candidate.finish();
            candidate.cleanup();
            candidate.update();
            assert!(
                candidate
                    .world()
                    .resource::<crate::world::streaming::WorldLoadReport>()
                    .loaded_from_save
            );
            drop(candidate);

            open.fixed_step = Duration::from_millis(50);
            let mut wrong = assembly_app();
            open.build(&mut wrong);
            assert_eq!(
                wrong.world().resource::<ModuleBuildFailure>().code,
                "save.fixed_step_mismatch"
            );
            assert!(!wrong.world().contains_resource::<GameDefinition>());
        }

        archive.definition_fingerprint[0] ^= 1;
        let paths = SavePaths::new(&root);
        write_world_meta_with_frozen(&paths, &meta, Some(&archive)).unwrap();
        let original = std::fs::read(paths.world_meta()).unwrap();
        let auto = module(TerrainMode::Streaming, Some(root.clone()));
        let mut wrong = assembly_app();
        auto.build(&mut wrong);
        assert_eq!(
            wrong.world().resource::<ModuleBuildFailure>().code,
            "save.rule_definition"
        );
        assert!(!wrong.world().contains_resource::<GameDefinition>());
        assert_eq!(std::fs::read(paths.world_meta()).unwrap(), original);

        std::fs::write(paths.world_meta(), &original[..10]).unwrap();
        let mut truncated = assembly_app();
        auto.build(&mut truncated);
        assert!(truncated.world().contains_resource::<ModuleBuildFailure>());
        assert!(!truncated.world().contains_resource::<RuleSaveSession>());
        assert_eq!(std::fs::read(paths.world_meta()).unwrap(), original[..10]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ordinary_writable_create_freezes_death_only_rules_and_grouping() {
        use crate::rules::{PreparedRules, RuleSaveSession, RuleTick, SurvivalDefaults};

        let root = survival_path();
        let mut create = module(TerrainMode::Streaming, Some(root.clone()));
        create.slot_mode = WorldSlotMode::Create;
        let mut app = assembly_app();
        app.insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
            Duration::ZERO,
        ));
        create.build(&mut app);
        assert_eq!(app.world().get_resource::<ModuleBuildFailure>(), None);

        let rules = app.world().resource::<PreparedRules>().clone();
        assert!(
            !rules.survival(),
            "常规建档未开饥饿时也必须冻结规则，但饥饿默认关闭"
        );
        let expected = crate::rules::source::with_options(&[], RuleOptions::survival(false))
            .unwrap()
            .into_prepared();
        assert_eq!(rules.fingerprint(), expected.fingerprint());
        let starvation = rules
            .program()
            .rules()
            .iter()
            .find(|rule| rule.id == "core:starvation")
            .expect("冻结程序包含饥饿声明");
        assert!(!starvation.enabled, "默认关闭饥饿，但保留声明");
        let death = rules
            .program()
            .rules()
            .iter()
            .find(|rule| rule.id == "core:death")
            .expect("冻结程序包含死亡规则");
        assert!(death.enabled);
        assert!(!rules.plan().batches().is_empty(), "必须冻结自动分组系统图");
        assert!(app.world().contains_resource::<RuleSaveSession>());
        assert!(app.world().resource::<RuleSaveSession>().0.is_none());
        assert!(!app.world().contains_resource::<SurvivalDefaults>());
        assert!(app.world().contains_resource::<RuleTick>());

        app.finish();
        app.cleanup();
        app.update();
        assert_eq!(app.world().get_resource::<ModuleBuildFailure>(), None);
        drop(app);

        let (meta, frozen) = read_slot(&root).unwrap();
        let archive = frozen.expect("常规 Create 必须写出 v3 冻结规则与调度图");
        for section in ["core:program", "core:schedule"] {
            assert!(
                archive.sections.iter().any(|s| s.id == section),
                "缺少冻结段 {section}"
            );
        }
        let (saved_rules, _) = crate::rules::RuleCheckpoint::prepare_frozen(&archive).unwrap();
        assert_eq!(saved_rules.fingerprint(), rules.fingerprint());
        let (_, options) = read_creation_config(&root).unwrap();
        let options = options.expect("v3 档可以复制建档配置");
        assert_eq!(options.survival, Some(false));
        assert_eq!(options.interval_ticks, Some(60));
        assert_eq!(options.damage_amount, Some(1));

        let before = save_tree(&root);
        let mut open = module(TerrainMode::Streaming, Some(root.clone()));
        open.slot_mode = WorldSlotMode::Open;
        let mut reopened = assembly_app();
        reopened.insert_resource(crate::world::WorldSaveConfig {
            autosave_interval_ticks: None,
        });
        open.build(&mut reopened);
        assert_eq!(reopened.world().get_resource::<ModuleBuildFailure>(), None);
        assert_eq!(
            reopened.world().resource::<RuleSaveSession>().0.as_ref(),
            Some(&archive)
        );
        assert_eq!(
            reopened.world().resource::<PreparedRules>().fingerprint(),
            rules.fingerprint()
        );
        reopened.finish();
        reopened.cleanup();
        reopened.update();
        assert!(
            reopened
                .world()
                .resource::<crate::world::streaming::WorldLoadReport>()
                .loaded_from_save
        );
        drop(reopened);
        assert_eq!(save_tree(&root), before, "普通打开不改写冻结段或原档");
        assert_eq!(read_slot_meta(&root).unwrap(), meta);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ruleless_profiles_and_compat_entries_remain_unfrozen() {
        use crate::rules::{PreparedRules, RuleSaveSession, RuleTick};

        // 非 gameplay/death 的裁剪 profile：保留无规则语义，不写 v3 冻结段。
        let root = survival_path();
        let mut create = module(TerrainMode::Streaming, Some(root.clone()));
        create.slot_mode = WorldSlotMode::Create;
        create.plugins = Some(
            REQUIRED_WORLD_PLUGINS
                .iter()
                .map(|id| id.to_string())
                .collect(),
        );
        let mut app = assembly_app();
        app.insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
            Duration::ZERO,
        ));
        create.build(&mut app);
        assert_eq!(app.world().get_resource::<ModuleBuildFailure>(), None);
        assert!(!app.world().contains_resource::<PreparedRules>());
        assert!(!app.world().contains_resource::<RuleSaveSession>());
        assert!(!app.world().contains_resource::<RuleTick>());
        app.finish();
        app.cleanup();
        app.update();
        assert_eq!(app.world().get_resource::<ModuleBuildFailure>(), None);
        drop(app);
        assert!(read_slot(&root).unwrap().1.is_none());
        std::fs::remove_dir_all(root).unwrap();

        // 无存档测试世界：沿用原入口，不安装冻结 PreparedRules。
        let mut no_save = module(TerrainMode::Eager, None);
        no_save.slot_mode = WorldSlotMode::Auto;
        let mut app = assembly_app();
        no_save.build(&mut app);
        assert_eq!(app.world().get_resource::<ModuleBuildFailure>(), None);
        assert!(!app.world().contains_resource::<PreparedRules>());
        assert!(!app.world().contains_resource::<RuleSaveSession>());
        assert!(app.world().contains_resource::<RuleTick>());

        // 普通 Auto 兼容入口（目录尚无存档）：仍按旧 v2 流程，不升级成冻结世界。
        let root = survival_path();
        let mut compat = module(TerrainMode::Streaming, Some(root.clone()));
        compat.slot_mode = WorldSlotMode::Auto;
        let mut app = assembly_app();
        compat.build(&mut app);
        assert_eq!(app.world().get_resource::<ModuleBuildFailure>(), None);
        assert!(!app.world().contains_resource::<PreparedRules>());
        assert!(!app.world().contains_resource::<RuleSaveSession>());
        drop(app);
        if root.exists() {
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn explicit_slots_restore_independent_profiles_and_reject_replacement() {
        let root = std::env::temp_dir().join(format!(
            "voxel-slot-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        for (name, value) in [("A", 9), ("B", 3)] {
            let path = root.join(name);
            let mut create = module(TerrainMode::Streaming, Some(path.clone()));
            create.slot_mode = WorldSlotMode::Create;
            create.mods = CoreMods::new().push(BackendParamMod);
            let mut profile = REQUIRED_WORLD_PLUGINS.to_vec();
            if name == "B" {
                profile.push("prediction");
            }
            create.plugins = Some(profile.iter().map(|id| id.to_string()).collect());
            create
                .param_overrides
                .insert("test:backend.radius".into(), value);
            let mut app = assembly_app();
            create.build(&mut app);
            assert_eq!(app.world().get_resource::<ModuleBuildFailure>(), None);
            assert!(!app.world().contains_resource::<RuleSaveSession>());
            assert!(!app
                .world()
                .contains_resource::<crate::rules::PreparedRules>());
            assert!(
                !path.exists(),
                "Create 装配只校验并准备父目录，最终槽由首次发布原子创建"
            );
            app.finish();
            app.cleanup();
            app.update();
            assert!(path.is_dir());
            let meta = read_slot_meta(&path).unwrap();
            assert!(read_slot(&path).unwrap().1.is_none());
            assert!(!meta.bodies.is_empty());
            assert_eq!(meta.params[0].value, value);
            assert_eq!(
                meta.plugins.iter().any(|id| id == "prediction"),
                name == "B"
            );
            drop(app);
            let mut duplicate = assembly_app();
            create.build(&mut duplicate);
            assert_eq!(
                duplicate.world().resource::<ModuleBuildFailure>().code,
                "save.slot_exists"
            );
        }
        for (name, value, mode) in [
            ("B", 3, WorldSlotMode::Open),
            ("A", 9, WorldSlotMode::Open),
            ("A", 9, WorldSlotMode::Auto),
        ] {
            let path = root.join(name);
            let mut open = module(TerrainMode::Streaming, Some(path.clone()));
            open.slot_mode = mode;
            open.mods = CoreMods::new().push(BackendParamMod);
            open.plugins = Some(vec!["bogus".into()]);
            open.param_overrides
                .insert("test:backend.radius".into(), 15);
            let mut app = assembly_app();
            open.build(&mut app);
            assert_eq!(app.world().get_resource::<ModuleBuildFailure>(), None);
            assert_eq!(
                app.world()
                    .resource::<ParamTable>()
                    .get_mod("test:backend", "radius")
                    .unwrap()
                    .value,
                value
            );
            app.finish();
            app.cleanup();
            app.update();
            assert!(
                app.world()
                    .resource::<crate::world::streaming::WorldLoadReport>()
                    .loaded_from_save
            );
            drop(app);
            let bytes = std::fs::read(path.join("world.meta")).unwrap();
            open.mods = CoreMods::new();
            let mut wrong = assembly_app();
            open.build(&mut wrong);
            assert_eq!(
                wrong.world().resource::<ModuleBuildFailure>().code,
                "save.missing_mod"
            );
            assert_eq!(bytes, std::fs::read(path.join("world.meta")).unwrap());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "physics")]
    mod actor_slot {
        use super::*;
        use bevy::time::TimeUpdateStrategy;
        use game_engine::{
            body_key::BodyKey,
            identity::StableEntityId,
            voxel::{
                chunk_voxels_per_axis, ChunkKey, MaxDepth, VoxOpsWrite, VoxTree, VoxVolume,
                VoxelBox, VoxelDirtySet, VoxelInterner, CHUNK_DEPTH,
            },
        };

        use crate::{
            dev::voxel_viewer::VOXEL_VIEWER_SOURCE,
            input::{control::LocalPlayer, raw::RawInputFrame, staging::InputStaging, CoreActions},
            static_data::voxel::{DEFAULT_VOXEL_SIZE, STONE_BLOCK},
            voxel::{terrain::generation::WorldGenerator, PendingUnloads},
            world::{SaveNow, WorldSaveStatus, WorldSeed},
        };

        fn boot_slot(path: &std::path::Path, mode: WorldSlotMode, viewer: bool) -> App {
            let mut slot = module(TerrainMode::Streaming, Some(path.to_owned()));
            slot.slot_mode = mode;
            slot.voxel_viewer = viewer;
            let mut app = assembly_app();
            app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
            slot.build(&mut app);
            app.finish();
            app.cleanup();
            app.update();
            app
        }

        fn step(app: &mut App) {
            let mut time = app.world_mut().resource_mut::<Time<Fixed>>();
            let dt = time.timestep();
            time.accumulate_overstep(dt);
            app.update();
        }

        fn write_edited_floor(app: &mut App) -> f32 {
            let world = app.world_mut();
            // 无视图的建档夹具先编辑地板，再让首次玩家出生在重开后完成。
            // v3 明确保存这一请求，不能从玩家缺席推断是否需要重生。
            world.insert_resource(crate::world::save::PendingViewerSpawn);
            let config = *world.resource::<TerrainConfig>();
            let seed = *world.resource::<WorldSeed>();
            let generated = WorldGenerator::new(seed, config.biome).column_surface(0, 0);
            let axis = chunk_voxels_per_axis();
            let chunk_y = generated.div_euclid(axis);
            let local_y = axis / 2 - 1;
            assert_ne!(generated, chunk_y * axis + local_y + 1);
            let (root, id) = world
                .query_filtered::<(Entity, &StableEntityId), With<VoxVolume>>()
                .single(world)
                .map(|(root, id)| (root, *id))
                .unwrap();
            for x in [-1, 0] {
                for z in [-1, 0] {
                    let key = ChunkKey::new(x, chunk_y, z);
                    let mut tree = VoxTree::new(MaxDepth::new(CHUNK_DEPTH));
                    for world_x in -2_i32..=2 {
                        for world_z in -2_i32..=2 {
                            if world_x.div_euclid(axis) == x && world_z.div_euclid(axis) == z {
                                tree.set(
                                    world.resource_mut::<VoxelInterner>().inner_mut(),
                                    IVec3::new(
                                        world_x.rem_euclid(axis),
                                        local_y,
                                        world_z.rem_euclid(axis),
                                    ),
                                    STONE_BLOCK,
                                );
                            }
                        }
                    }
                    world
                        .get_mut::<VoxVolume>(root)
                        .unwrap()
                        .insert_chunk(key, tree);
                    world.resource_mut::<VoxelDirtySet>().mark_edited_for(
                        Some(BodyKey::from(id)),
                        key,
                        VoxelBox::FULL,
                    );
                }
            }
            // Tick 0 命中自动存档，所以只断言本次 SaveNow 恰好落盘一次。
            let before = world.resource::<WorldSaveStatus>().saves;
            world.write_message(SaveNow);
            step(app);
            assert_eq!(app.world().resource::<WorldSaveStatus>().saves, before + 1);
            (chunk_y * axis + local_y + 1) as f32 * DEFAULT_VOXEL_SIZE.to_num::<f32>()
        }

        fn player_position(app: &mut App) -> Option<Vec3> {
            let world = app.world_mut();
            world
                .query_filtered::<&Transform, With<LocalPlayer>>()
                .single(world)
                .ok()
                .map(|t| t.translation)
        }

        fn player_height(app: &mut App) -> Option<f32> {
            player_position(app).map(|p| p.y)
        }

        fn slot_path() -> PathBuf {
            std::env::temp_dir().join(format!(
                "actor-slot-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ))
        }

        #[test]
        fn reopened_slot_waits_and_stands_on_the_saved_floor() {
            let root = slot_path();
            let surface = write_edited_floor(&mut boot_slot(&root, WorldSlotMode::Create, false));
            let mut open = boot_slot(&root, WorldSlotMode::Open, true);
            assert!(
                open.world()
                    .resource::<crate::world::streaming::WorldLoadReport>()
                    .loaded_from_save
            );
            assert_eq!(player_height(&mut open), None);
            step(&mut open);
            assert_eq!(
                player_height(&mut open),
                None,
                "loaded voxels alone cannot admit a player"
            );
            let mut admitted = None;
            for i in 0..50 {
                step(&mut open);
                if player_height(&mut open).is_some() {
                    admitted = Some(i);
                    break;
                }
            }
            assert!(
                admitted.is_some(),
                "ready saved terrain must admit the player"
            );
            // 落地要几步：等脚下这一停稳（连续两次高度几乎不动）再开始盯。
            let mut previous = f32::NAN;
            let mut still = 0;
            for _ in 0..50 {
                step(&mut open);
                let y = player_height(&mut open).expect("actor stays spawned once admitted");
                still = if (y - previous).abs() < 0.001 {
                    still + 1
                } else {
                    0
                };
                previous = y;
                if still == 2 {
                    break;
                }
            }
            assert_eq!(still, 2, "player never settled on the saved floor");
            // 区块卸载会重建相邻碰撞体，但不允许把玩家折进地里：
            // 这里曾经因为暂停刚体而丢掉接触，下沉 11cm 再被推回来。
            let mut unloaded = false;
            let mut clean = 0;
            for i in 0..120 {
                step(&mut open);
                let y = player_height(&mut open).expect("actor stays spawned once admitted");
                assert!(
                    (y - surface).abs() < 0.02,
                    "step {i}: feet at {y}, saved floor at {surface}"
                );
                unloaded |= !open.world().resource::<PendingUnloads>().0.is_empty();
                clean = if unloaded { clean + 1 } else { 0 };
                if clean == 10 {
                    break;
                }
            }
            assert!(unloaded, "window must cover a chunk unload");
            assert_eq!(clean, 10, "player fell through during streaming");
            drop(open);
            std::fs::remove_dir_all(root).unwrap();
        }

        fn submit_player_input<const N: usize>(
            app: &App,
            pressed: [&str; N],
            axis: (f32, f32),
            look_yaw: f32,
            seq: u64,
        ) {
            let (frame, unknown) = RawInputFrame::from_names::<CoreActions>(
                pressed,
                pressed,
                [],
                axis,
                (look_yaw, 0.0),
                seq,
                0,
            );
            assert!(unknown.is_empty());
            app.world()
                .resource::<InputStaging>()
                .submit(VOXEL_VIEWER_SOURCE, frame);
        }

        #[test]
        fn reopened_slot_moves_with_input_and_jumps_off_the_saved_floor() {
            let root = slot_path();
            let surface = write_edited_floor(&mut boot_slot(&root, WorldSlotMode::Create, false));
            let mut open = boot_slot(&root, WorldSlotMode::Open, true);
            for _ in 0..60 {
                step(&mut open);
            }
            let start = player_position(&mut open).expect("ready slot must spawn the player");
            assert!((start.y - surface).abs() < 0.02);

            // 模拟 Godot 一帧内按下前进并左转约 90°。应沿 -X 移动，而非世界 -Z。
            submit_player_input(&open, ["move_forward"], (0.0, 1.0), -524.0, 1);
            for _ in 0..8 {
                step(&mut open);
            }
            let moved = player_position(&mut open).unwrap();
            assert!(
                moved.x < start.x - 0.5,
                "player did not move forward: {start} -> {moved}"
            );
            assert!((moved.z - start.z).abs() < 0.03);
            assert!((moved.y - surface).abs() < 0.02);

            submit_player_input(&open, ["jump"], (0.0, 0.0), 0.0, 2);
            for _ in 0..5 {
                step(&mut open);
            }
            assert!(
                player_height(&mut open).unwrap() > surface + 0.25,
                "jump must lift the player off the saved floor"
            );
            drop(open);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn active_mod_ui_uses_the_created_and_frozen_package_subset() {
        let root = std::env::temp_dir().join(format!(
            "active-mod-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let fishing = ui_test_package(&root, "fishing");
        let extra = ui_test_package(&root, "unselected");
        let sidecar = fishing.source.join("ui.json");
        let path = root.join("world");
        let (tx, rx) = crossbeam_channel::bounded(1);
        let mut create = module(TerrainMode::Streaming, Some(path.clone()));
        create.slot_mode = WorldSlotMode::Create;
        create.active_mod_ui_tx = Some(tx);
        create.plugins = Some(
            REQUIRED_WORLD_PLUGINS
                .iter()
                .map(|id| id.to_string())
                .collect(),
        );
        create.packages = vec![fishing.clone()];
        let mut app = assembly_app();
        create.build(&mut app);
        assert!(app.world().get_resource::<ModuleBuildFailure>().is_none());
        let expected = ActiveModUi {
            id: "fishing".into(),
            descriptor: "{\"label\":\"fishing\"}".into(),
            actions: vec!["fishing_first".into(), "fishing_second".into()],
        };
        assert_eq!(
            rx.try_recv().unwrap().as_slice(),
            std::slice::from_ref(&expected)
        );
        app.finish();
        app.cleanup();
        app.update();
        drop(app);

        let mut open = module(TerrainMode::Streaming, Some(path));
        open.slot_mode = WorldSlotMode::Open;
        open.packages = vec![extra, fishing];
        let malformed_json = r#"{"label":}"#;
        for (bytes, descriptor) in [
            (
                Some(expected.descriptor.as_bytes()),
                Some(expected.descriptor.as_str()),
            ),
            (Some(malformed_json.as_bytes()), Some(malformed_json)),
            (Some(&[0xff]), None),
            (None, None),
        ] {
            if let Some(bytes) = bytes {
                std::fs::write(&sidecar, bytes).unwrap();
            } else {
                std::fs::remove_file(&sidecar).unwrap();
            }
            let (tx, rx) = crossbeam_channel::bounded(1);
            open.active_mod_ui_tx = Some(tx);
            let mut app = assembly_app();
            open.build(&mut app);
            assert_eq!(app.world().get_resource::<ModuleBuildFailure>(), None);
            let expected_rows: Vec<_> = descriptor
                .map(|descriptor| ActiveModUi {
                    descriptor: descriptor.into(),
                    ..expected.clone()
                })
                .into_iter()
                .collect();
            assert_eq!(rx.try_recv().unwrap(), expected_rows);
            app.finish();
            app.cleanup();
            app.update();
            assert!(app.should_exit().is_none());
            assert!(
                app.world()
                    .resource::<crate::world::streaming::WorldLoadReport>()
                    .loaded_from_save,
                "must restore the saved world regardless of the sidecar"
            );
            let actions = app.world().resource::<ResolvedActions>();
            assert!(actions.lookup("fishing_first").is_some());
            assert!(actions.lookup("unselected_first").is_none());
        }

        // Restore a valid descriptor so an empty channel proves the assembly was rejected.
        std::fs::write(&sidecar, &expected.descriptor).unwrap();
        let (tx, rx) = crossbeam_channel::bounded(1);
        open.active_mod_ui_tx = Some(tx);
        open.packages[1].manifest.version += 1;
        let mut app = assembly_app();
        open.build(&mut app);
        assert_eq!(
            app.world().resource::<ModuleBuildFailure>().code,
            "save.mod_version_mismatch"
        );
        assert!(rx.try_recv().is_err(), "rejected package must not stage UI");
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn ui_test_package(root: &std::path::Path, id: &str) -> LoadedPackage {
        let source = root.join(id);
        std::fs::create_dir_all(&source).unwrap();
        let manifest = format!(
            r#"{{"id":"{id}","version":1,"engine_api":1,"actions":["{id}_second","{id}_first"]}}"#
        );
        std::fs::write(source.join(crate::package::PACKAGE_MANIFEST_FILE), manifest).unwrap();
        std::fs::write(source.join("ui.json"), format!(r#"{{"label":"{id}"}}"#)).unwrap();
        crate::package::load_package(&source).unwrap()
    }

    /// 静态表句柄复用：Godot 在起线程前持有 ObjectTablesHandle，
    /// CoreGameModule 必须先把它塞进 App，StaticDataPlugin 的 init_resource
    /// 才会沿用它；否则 Godot 的 current() 永远是 None。
    #[test]
    fn object_tables_handle_is_reused_by_static_data_plugin() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(Time::<Fixed>::from_hz(60.0));
        app.insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
            Duration::from_millis(20),
        ));

        let handle = crate::static_data::ObjectTablesHandle::default();
        let mut module = module(TerrainMode::Eager, None);
        module.object_tables = Some(handle.clone());
        module.build(&mut app);
        app.world_mut().run_schedule(Startup);

        let published = handle.current().expect("启动后句柄必须已发布静态表");
        assert_eq!(published.generation(), 1);
        assert_eq!(
            app.world()
                .resource::<crate::static_data::ObjectTables>()
                .generation(),
            1,
            "StaticDataPlugin 必须写入同一个 App 资源"
        );
    }

    /// 装配顺序回归：TerrainMode / SaveRoot 必须赶在 CoreGame.build 之前进 App，
    /// 否则 TerrainPlugin 注册 Eager 那套系统、StreamingWorldPlugin 保持 NoStore，
    /// 而且全程静默 —— 只能靠断言资源把这类「装错了但不报错」挡住。
    ///
    /// 只走装配（[CoreGameModule::build]），不调 run_bevy_backend，因此没有
    /// runner 线程；Streaming + SaveRoot 会由 StreamingWorldPlugin 建出 SaveStore，
    /// 那个 IO 线程全程空闲、随 App 析构时 join。
    #[test]
    fn streaming_config_installs_save_root_and_mode() {
        let save_dir = std::env::temp_dir().join("game-core-streaming-assembly");
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(Time::<Fixed>::from_hz(60.0));
        app.insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
            Duration::from_millis(20),
        ));

        module(TerrainMode::Streaming, Some(save_dir.clone())).build(&mut app);

        assert_eq!(
            app.world().get_resource::<TerrainMode>(),
            Some(&TerrainMode::Streaming),
            "TerrainMode 必须在 CoreGame.build 之前插入，否则地形按 Eager 装配"
        );
        let root = app
            .world()
            .get_resource::<SaveRoot>()
            .expect("save_dir 为 Some 时必须插入 SaveRoot，否则存档层不会被启用");
        assert_eq!(root.0, save_dir);
    }

    /// 只做装配、不跑调度：插件选择测试只需要看 App 里留下了什么资源。
    fn assembly_app() -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(Time::<Fixed>::from_hz(60.0));
        app
    }

    /// plugins = None 必须与旧行为逐项一致：默认 profile 的解析结果（装配顺序）。
    ///
    /// `ActivePlugins` 记的是 resolve 之后的序列，不是注册表顺序——例如
    /// `block_edit` 会被排到它依赖的 world / game_voxel / camera / gameplay 之后。
    #[test]
    fn plugins_none_uses_default_profile() {
        let mut app = assembly_app();
        let mut module = module(TerrainMode::Eager, None);
        module.plugins = None;
        module.build(&mut app);

        let expected: Vec<&str> = resolve_plugins(&default_plugin_selection())
            .expect("默认 profile 必须可解析")
            .iter()
            .map(|entry| entry.id)
            .collect();
        assert_eq!(
            app.world().resource::<ActivePlugins>().ids(),
            &expected[..],
            "None 必须装配默认 profile（default_plugin_selection 的解析结果）"
        );
    }

    /// 显式选择只装选中的插件（及其依赖）；顺序以 resolve 结果为准，不写死。
    #[test]
    fn plugins_some_overrides_selection() {
        let mut app = assembly_app();
        let mut module = module(TerrainMode::Eager, None);
        module.plugins = Some(vec!["input".to_string(), "presentation".to_string()]);
        module.build(&mut app);

        let active = app.world().resource::<ActivePlugins>();
        assert_eq!(active.ids().len(), 2, "只应装配选中的两个插件");
        assert!(active.ids().contains(&"input"));
        assert!(active.ids().contains(&"presentation"));
        assert!(
            app.world().get_resource::<ModuleBuildFailure>().is_none(),
            "合法选择不应留下 ModuleBuildFailure"
        );
    }

    /// 选择叶子插件时，requires 必须自动补齐（block_edit -> world/game_voxel/camera/gameplay）。
    #[test]
    fn plugins_some_auto_adds_requires() {
        let mut app = assembly_app();
        let mut module = module(TerrainMode::Eager, None);
        module.plugins = Some(vec!["block_edit".to_string()]);
        module.build(&mut app);

        let active = app.world().resource::<ActivePlugins>();
        for required in ["block_edit", "world", "game_voxel", "camera", "gameplay"] {
            assert!(
                active.ids().contains(&required),
                "REQUIRES_BLOCK_EDIT 要求装配 {required}，实际：{:?}",
                active.ids()
            );
        }
    }

    /// 未知 id 结构化失败：只留 ModuleBuildFailure，不 panic，也不写入 ActivePlugins。
    #[test]
    fn unknown_plugin_fails_structurally() {
        let mut app = assembly_app();
        let mut module = module(TerrainMode::Eager, None);
        module.plugins = Some(vec!["no_such_plugin".to_string()]);
        module.build(&mut app);

        let failure = app
            .world()
            .get_resource::<ModuleBuildFailure>()
            .expect("未知插件必须留下 ModuleBuildFailure");
        assert_eq!(failure.code, "profile.unknown_plugin");
        assert!(
            app.world().get_resource::<ActivePlugins>().is_none(),
            "解析失败必须零写入（不能有 ActivePlugins）"
        );
    }

    #[test]
    fn readonly_explicit_disallowed_plugin_is_rejected_by_role() {
        let mut app = assembly_app();
        let mut module = module(TerrainMode::Eager, None);
        module.read_only = true;
        module.plugins = Some(vec!["gameplay".to_string()]);
        module.build(&mut app);

        let failure = app
            .world()
            .get_resource::<ModuleBuildFailure>()
            .expect("只读显式玩法插件必须留下角色错误");
        assert_eq!(failure.code, "profile.role_rejected");
        assert!(
            app.world().get_resource::<ActivePlugins>().is_none(),
            "角色拒绝必须零写入（不能有 ActivePlugins）"
        );
    }
}
