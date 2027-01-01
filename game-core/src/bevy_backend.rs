//! 后台 Bevy App 的 game-core 装配。
//!
//! runner / 通道 / 生命周期在 game-engine::backend；这里只提供本游戏的
//! 配置、demo / perf / 体素地形组合与 FFI 入口。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bevy::prelude::*;
use crossbeam_channel::{Receiver, Sender};

use game_engine::backend::{self, EngineConfig, GameModule, ModuleBuildFailure};
use game_engine::residency::MemorySoftLimitHandle;

use crate::app::{CoreGameBuilder, GameDefinition};
use crate::dev::demo::DemoPlugin;
use crate::mods::default_core_mods;
use crate::spec::{ClientBridge, CoreSpec, SessionTables};
use crate::static_data::ObjectTablesHandle;
use crate::voxel::terrain::{TerrainConfig, TerrainMode, VoxelLodHandle, VoxelLodRuntime};
use crate::world::streaming::ObserverDrivenStreamingPlayer;

pub mod compiled_survival;
pub use compiled_survival::{
    register_save_module, run_bevy_backend_compiled_survival,
    run_bevy_backend_compiled_survival_with_plugins,
    run_bevy_backend_compiled_survival_with_tables,
    run_bevy_backend_compiled_survival_with_tables_for_launch, CompiledSurvivalLaunch,
    CompiledWorldOptions, SaveModule, SaveModules,
};

// 消息类型由引擎定义，重导出保持 godot 侧路径不变。
pub use game_engine::backend::{BevyControlMsg, BevyLifecycleMsg, FromBevy};
// 内存软上限句柄同理：FFI 只依赖 game-core，不直接依赖 game-engine。
pub use game_engine::residency::{
    MemorySoftLimitHandle as MemoryLimitHandle, MemorySoftLimitOverride,
};

fn module_error(code: &str, message: impl Into<String>) -> ModuleBuildFailure {
    ModuleBuildFailure {
        code: code.into(),
        message: message.into(),
    }
}

/// 开发演示 / 性能 / 流式探针共用的显式内置 profile。
///
/// 包含完整世界、体素、表现与输入链，但不含 `death`：这些场景没有真实死亡
/// 结算需求，避免隐式安装旧规则执行器。正式 API4 编译生存仍使用显式包含
/// `death` 的 `compiled_survival::COMPILED_SURVIVAL_PROFILE`。
const DEV_BACKEND_PROFILE: &[&str] = &[
    "input",
    "presentation",
    "stable_id",
    "spatial",
    "aoi",
    "gameplay",
    "movement",
    "camera",
    "block_edit",
    "world",
    "game_voxel",
    "terrain",
    "streaming",
    "voxel_mesh_refresh",
    "prediction",
    "sync_register",
];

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
    /// [crate::world::StreamingWorldPlugin]（驻留 + 世界区块）；不接存档层，
    /// 完全不碰磁盘。Eager 下一个都不装，所以既有入口的行为完全不变。
    pub terrain_mode: TerrainMode,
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
            terrain_mode: TerrainMode::Eager,
            memory_soft_limit: None,
            object_tables: None,
        }
    }
}

/// 实际持有 `ClientBridge<CoreSpec>` 的宿主包装：装配成功后把字段单槽接入
/// `Last` 字段发布系统（本地/远端投影同步都在其前完成）。
struct FieldPublishModule {
    inner: BevyBackendConfig,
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

impl BevyBackendConfig {
    fn build(&self, app: &mut App) {
        if let Err(failure) = self.assemble_world(app) {
            app.insert_resource(failure);
        }
    }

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
        // 生成系统；CoreGame.build 装配，所以必须**先**插入。
        // 顺序反了不会报错，只会被静默当成默认值（Eager）。
        app.insert_resource(self.terrain_mode);
        // 内存软上限覆盖：与 VoxelLodHandle 同一模式（Godot 主线程写共享句柄）。
        if let Some(handle) = &self.memory_soft_limit {
            app.insert_resource(MemorySoftLimitOverride::from_handle(handle.clone()));
        }
        // 静态表句柄必须早于 CoreGame.build：StaticDataPlugin 的 init_resource
        // 不会覆盖已有资源，启动表会直接发布进 Godot 持有的这份句柄。
        if let Some(handle) = &self.object_tables {
            app.insert_resource(handle.clone());
        }
        // 仅 dev 流式入口允许相机请求远端地形并在就绪后移动测试玩家。
        if self.terrain_mode == TerrainMode::Streaming
            && self.voxel_viewer
            && !self.enable_demo
            && !self.gameplay_test
        {
            app.insert_resource(ObserverDrivenStreamingPlayer);
        }
    }

    fn assemble_world(&self, app: &mut App) -> Result<(), ModuleBuildFailure> {
        let builder = CoreGameBuilder::new(default_core_mods(), &BTreeMap::new())
            .profile(DEV_BACKEND_PROFILE);
        let prepared = builder
            .try_prepare()
            .map_err(|error| module_error(error.code(), error.to_string()))?;
        self.insert_startup_resources(app);
        prepared.install(app);
        self.publish_and_install_extras(app);
        Ok(())
    }

    fn publish_and_install_extras(&self, app: &mut App) {
        if let Some(tx) = &self.session_tables_tx {
            let _ = tx.try_send(app.world().resource::<GameDefinition>().tables().clone());
        }
        if self.terrain_perf {
            let config = *app.world().resource::<TerrainConfig>();
            app.add_plugins(crate::dev::perf::VoxelPerfPlugin::new(config));
        }
        if self.voxel_viewer {
            // 体素视图负责请求玩家出生。
            app.add_plugins(crate::dev::voxel_viewer::VoxelViewerPlugin);
        } else if self.gameplay_test {
            // 测试场景自带平台 / 玩家 / 相机，不再叠加 demo 或性能实体。
            app.add_plugins(crate::dev::gameplay_test::GameplayTestPlugin);
        } else if let Some(perf_entity_count) = self.perf_entity_count {
            app.add_plugins(crate::dev::perf::PerfDemoPlugin {
                entity_count: perf_entity_count,
            });
        } else if self.enable_demo {
            app.add_plugins(DemoPlugin);
        }
    }
}

/// 后台 Bevy App 的主入口函数，由 godot-client-ext/src/bevy_runtime_node.rs 在新线程中调用。
pub fn run_bevy_backend(
    ctrl_rx: Receiver<BevyControlMsg>,
    life_tx: Sender<FromBevy>,
    session: u64,
    config: BevyBackendConfig,
    bridge: ClientBridge,
) {
    let valid_fixed_step = Duration::try_from_secs_f64(config.fixed_hz.recip())
        .ok()
        .is_some_and(|dt| !dt.is_zero());
    if !valid_fixed_step {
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
    }
    let field_slot = bridge.field_frame_slot();
    let _ = backend::run_headless::<CoreSpec, _>(
        EngineConfig {
            runner_hz: config.runner_hz,
            fixed_hz: config.fixed_hz,
        },
        FieldPublishModule {
            inner: config,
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
    use crate::world::ActivePlugins;
    use std::time::Duration;

    /// 只关心装配顺序：其它装饰字段全关，避免把 demo / perf / 观察者一起拉起来。
    fn module(terrain_mode: TerrainMode) -> BevyBackendConfig {
        BevyBackendConfig {
            enable_demo: false,
            terrain: Some(TerrainConfig::default()),
            terrain_mode,
            ..Default::default()
        }
    }

    #[test]
    fn invalid_fixed_rate_never_starts_backend() {
        for fixed_hz in [0.0, -1.0, f64::NAN, f64::INFINITY, 1.0e20] {
            let (_ctrl, rx) = crossbeam_channel::unbounded();
            let (tx, events) = crossbeam_channel::unbounded();
            run_bevy_backend(
                rx,
                tx,
                1,
                BevyBackendConfig {
                    fixed_hz,
                    enable_demo: false,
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
        }
    }

    #[test]
    fn dev_profile_installs_explicit_modules_without_legacy_rule_runtime() {
        use crate::gameplay::DeathPlugin;
        use crate::rules::{PreparedRules, RuleSaveSession, RuleTick};

        let mut app = assembly_app();
        module(TerrainMode::Eager).build(&mut app);
        assert_eq!(app.world().get_resource::<ModuleBuildFailure>(), None);
        assert!(!app.world().contains_resource::<PreparedRules>());
        assert!(!app.world().contains_resource::<RuleSaveSession>());
        assert!(!app.world().contains_resource::<RuleTick>());
        assert!(!app.is_plugin_added::<DeathPlugin>());

        let active = app.world().resource::<ActivePlugins>();
        assert!(!active.ids().contains(&"death"));
        for required in [
            "input",
            "presentation",
            "gameplay",
            "world",
            "game_voxel",
            "terrain",
            "streaming",
            "prediction",
        ] {
            assert!(
                active.ids().contains(&required),
                "开发演示内置 profile 缺少 {required}，实际：{:?}",
                active.ids()
            );
        }

        app.finish();
        app.cleanup();
        for _ in 0..2 {
            app.update();
        }
    }

    /// 静态表句柄复用：Godot 在起线程前持有 ObjectTablesHandle，
    /// BevyBackendConfig 必须先把它塞进 App，StaticDataPlugin 的 init_resource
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
        let mut module = module(TerrainMode::Eager);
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

    /// 装配顺序回归：TerrainMode 必须赶在 CoreGame.build 之前进 App，
    /// 否则 TerrainPlugin 注册 Eager 那套系统且全程静默 —— 只能靠断言资源挡住。
    #[test]
    fn streaming_config_installs_terrain_mode_without_legacy_save() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(Time::<Fixed>::from_hz(60.0));
        app.insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
            Duration::from_millis(20),
        ));

        module(TerrainMode::Streaming).build(&mut app);

        assert_eq!(
            app.world().get_resource::<TerrainMode>(),
            Some(&TerrainMode::Streaming),
            "TerrainMode 必须在 CoreGame.build 之前插入，否则地形按 Eager 装配"
        );
        assert!(
            !app.is_plugin_added::<game_engine::save::SavePlugin>(),
            "无盘 streaming 不得安装旧存档插件"
        );
        assert!(
            app.world()
                .get_resource::<game_engine::save::SaveConfig>()
                .is_none(),
            "无盘 streaming 不得接存档配置"
        );
        assert!(
            app.world()
                .get_resource::<game_engine::save::SaveStore>()
                .is_none(),
            "无盘 streaming 不得接旧存档层"
        );
    }

    /// 只做装配、不跑调度：装配顺序测试只需要看 App 里留下了什么资源。
    fn assembly_app() -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(Time::<Fixed>::from_hz(60.0));
        app.insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
            Duration::from_millis(20),
        ));
        app
    }
}
