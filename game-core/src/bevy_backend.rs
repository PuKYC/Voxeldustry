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
use crate::mods::{default_core_mods, CoreMods};
use crate::package::{collect_active_mod_ui, ActiveModUi, LoadedPackage};
use crate::rules::RuleTraceHandle;
use crate::spec::{ClientBridge, CoreSpec, SessionTables};
use crate::static_data::ObjectTablesHandle;
use crate::voxel::terrain::{TerrainConfig, TerrainMode, VoxelLodHandle, VoxelLodRuntime};
use crate::world::streaming::ObserverDrivenStreamingPlayer;
use crate::world::{default_plugin_selection, intern_plugin_selection};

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
            terrain_mode: TerrainMode::Eager,
            memory_soft_limit: None,
            object_tables: None,
            mods: default_core_mods(),
            param_overrides: BTreeMap::new(),
            plugins: None,
            packages: Vec::new(),
            active_mod_ui_tx: None,
            rule_trace: None,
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
        // 诊断控制/快照句柄必须在 CoreGame.build 之前插入：trace::install 注册的
        // Last 同步系统会读取它，默认关闭时不创建 RuleTrace。
        if let Some(handle) = &self.rule_trace {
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
        let selection = match self.plugins.as_deref() {
            None => default_plugin_selection(),
            Some(ids) => intern_plugin_selection(ids)
                .map_err(|error| module_error(error.code(), error.to_string()))?,
        };
        let packages: Vec<_> = self.packages.iter().collect();
        // 目录式包追加在编译期 mod 之后：两者共享同一套拓扑排序与冲突校验。
        // `to_mod` 会 leak 清单与补丁文本（启动一次，进程生命周期）。
        let mut mods = self.mods.clone();
        for package in &packages {
            mods = mods.push(package.to_mod::<CoreSpec>());
        }
        let builder = CoreGameBuilder::new(mods, &self.param_overrides).profile(&selection);
        let prepared = builder
            .try_prepare()
            .map_err(|error| module_error(error.code(), error.to_string()))?;
        self.insert_startup_resources(app);
        #[cfg(feature = "scripting")]
        insert_script_sources(app, &packages);
        prepared.install(app);
        self.publish_and_install_extras(app, &packages);
        Ok(())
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
            // 体素视图负责请求玩家出生。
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
    use crate::world::{resolve_plugins, ActivePlugins};
    use game_engine::modding::{Mod, ModManifest, ParamScope, ParamSpec, ParamTable, ParamType};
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

        let mut module = module(TerrainMode::Eager);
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
    fn memory_world_stays_unfrozen_without_rule_session() {
        use crate::rules::{PreparedRules, RuleSaveSession, RuleTick};

        let no_save = module(TerrainMode::Eager);
        let mut app = assembly_app();
        no_save.build(&mut app);
        assert_eq!(app.world().get_resource::<ModuleBuildFailure>(), None);
        assert!(!app.world().contains_resource::<PreparedRules>());
        assert!(!app.world().contains_resource::<RuleSaveSession>());
        assert!(app.world().contains_resource::<RuleTick>());
    }

    #[test]
    fn active_mod_ui_uses_the_assembled_packages() {
        let root = std::env::temp_dir().join(format!(
            "active-mod-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let fishing = ui_test_package(&root, "fishing");
        let (tx, rx) = crossbeam_channel::bounded(1);
        let mut module = module(TerrainMode::Eager);
        module.active_mod_ui_tx = Some(tx);
        module.packages = vec![fishing];
        let mut app = assembly_app();
        module.build(&mut app);
        assert!(app.world().get_resource::<ModuleBuildFailure>().is_none());
        let expected = ActiveModUi {
            id: "fishing".into(),
            descriptor: "{\"label\":\"fishing\"}".into(),
            actions: vec!["fishing_first".into(), "fishing_second".into()],
        };
        assert_eq!(rx.try_recv().unwrap(), vec![expected]);
        app.finish();
        app.cleanup();
        app.update();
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
    fn streaming_config_installs_terrain_mode_without_save_root() {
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
            app.world()
                .get_resource::<crate::world::SaveRoot>()
                .is_none(),
            "无盘 streaming 不得接存档根目录"
        );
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
        let mut module = module(TerrainMode::Eager);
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
        let mut module = module(TerrainMode::Eager);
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
        let mut module = module(TerrainMode::Eager);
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
        let mut module = module(TerrainMode::Eager);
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
}
