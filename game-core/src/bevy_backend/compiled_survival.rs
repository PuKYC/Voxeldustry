//! 新版编译生存的独立后台启动入口（流式地形、离线权威，调用方负责快照文件）。
//!
//! 本入口先装配固定的非体素 profile，新建时把 Godot 提供的内容包目录与种子
//! 交给 API4 预检/依赖解析/能力约束并冻结完整模拟定义；恢复时只从存档冻结定义
//! 重新冻结，不读取当前内容包。随后装配编译流式地形，不接旧存档或旧规则执行器。
//!
//! 启动时新建或恢复本地玩家（稳定 ID、Actor 实例、生存状态），并复用
//! `PresentationPlugin` / `CoreRequiredPerception` 的既有权限门控发布可见字段；
//! 同时以固定本地观察者订阅并独占该玩家所有权，将 `LocalProjection` 经标准
//! `install_field_publish` 发布到 `ClientBridge` 字段单槽。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use bevy::prelude::*;
use crossbeam_channel::{Receiver, Sender};
use game_engine::actor::ActorRuntime;
use game_engine::aoi::AoiObserver;
use game_engine::backend::{
    self, BevyControlMsg, EngineConfig, FromBevy, GameModule, ModuleBuildFailure,
};
use game_engine::bridge::FieldFrameSlot;
use game_engine::dynamic::DynamicWorld;
use game_engine::identity::{
    StableEntityId, StableEntityIndex, StableIdAllocator, StableIdWorldExt,
};
use game_engine::projection::ObserverId;
use game_engine::rollback::RenderHistory;
pub use game_engine::save_modules::{SaveModule, SaveModules};
use game_engine::spatial::Size;

use crate::actor::{LookDelta, MoveDirection};
use crate::app::{CoreGameBuilder, GameDefinition};
use crate::gameplay::Velocity;
use crate::input::control::{
    ControlledBy, ControlsEntity, InputSource, InputSourceId, LocalPlayer,
};
use crate::input::snapshot::{InputBuffer, PlayerInput};
use crate::input::ActorInputCaps;
use crate::mods::default_core_mods;
use crate::prediction::{Snapshot, HISTORY_CAPACITY};
use crate::presentation::local_projection::{LocalProjection, LocalProjectionPlugin};
use crate::presentation::payload::PresentationState;
use crate::presentation::PresentedTransform;
use crate::privacy::{CoreRequiredPerception, ExactHealth, PerceptionMask};
use crate::rules::{Hunger, SurvivalDefaults};
use crate::simulation_rules::frozen::{self, CompiledWorldParams};
use crate::simulation_rules::packages::compile_survival_from_frozen;
use crate::simulation_rules::CompiledSurvivalHost;
use crate::spec::{ClientBridge, CoreSpec, SessionTables};
use crate::static_data::prototype::{Prototype, PrototypeId, PROTOTYPE_PLAYER};
use crate::static_data::ObjectTablesHandle;

mod local_world;
mod packet;

/// 编译生存启动固定步频与渲染帧频（官方 60 Hz）。
pub const COMPILED_SURVIVAL_HZ: f64 = 60.0;

/// 编译生存固定 profile：只含非体素插件，不加载 world / streaming / 体素保存。
pub const COMPILED_SURVIVAL_PROFILE: &[&str] = &[
    "input",
    "presentation",
    "stable_id",
    "spatial",
    "aoi",
    "gameplay",
    "movement",
    "death",
    "camera",
    "prediction",
    "sync_register",
];

/// 本地玩家输入源 ID。
const LOCAL_SOURCE: InputSourceId = InputSourceId(1);

/// 本地玩家观察半径，与既有本地玩家装配保持一致。
const PLAYER_OBSERVER_RADIUS: f32 = 70.0;

/// 旧式本地玩家只有该感知位；生存组件要求 0b0100，因此血量默认不向本地泄露。
const LOCAL_PLAYER_PERCEPTION: u32 = 0b0001;

/// 单机权威直通投影的固定本地观察者。
const LOCAL_OBSERVER: ObserverId = ObserverId::new(1);

/// 新建编译生存世界的输入：API4 内容包目录与世界生成参数。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledWorldOptions {
    /// API4 内容包目录；只读包内普通文件，不加载脚本或可执行代码。
    pub content_packages: Vec<PathBuf>,
    /// 世界生成种子。
    pub seed: u64,
}

impl Default for CompiledWorldOptions {
    fn default() -> Self {
        Self {
            content_packages: Vec::new(),
            seed: frozen::DEFAULT_WORLD_SEED,
        }
    }
}

impl CompiledWorldOptions {
    fn params(&self) -> CompiledWorldParams {
        CompiledWorldParams {
            seed: self.seed,
            ..CompiledWorldParams::default()
        }
    }
}

/// 编译生存启动模式：新建（带内容包/参数）或从完整存档恢复。
#[derive(Clone, Debug)]
pub enum CompiledSurvivalLaunch {
    New(CompiledWorldOptions),
    Restore(Vec<u8>),
}

struct CompiledSessionOutputs {
    tables_tx: Sender<SessionTables>,
    objects_tx: Sender<ObjectTablesHandle>,
}

struct CompiledSurvivalModule {
    field_slot: FieldFrameSlot,
    outputs: Option<CompiledSessionOutputs>,
    launch: CompiledSurvivalLaunch,
    install: InstallPlugins,
}

type InstallPlugins = Box<dyn Fn(&mut App) -> Result<(), String> + Send + Sync>;

/// 在编译生存装配回调中注册可信 Rust 模块。`core:` 留给宿主检查点。
pub fn register_save_module<M: SaveModule>(app: &mut App) -> Result<(), String> {
    if M::ID.starts_with("core:") {
        return Err(format!("reserved save module ID {}", M::ID));
    }
    app.init_resource::<SaveModules>()
        .world_mut()
        .resource_mut::<SaveModules>()
        .register::<M>()
}

impl GameModule<CoreSpec> for CompiledSurvivalModule {
    fn build(&self, app: &mut App) {
        if let Err(failure) = self.assemble(app) {
            app.insert_resource(failure);
        }
    }
}

impl CompiledSurvivalModule {
    fn assemble(&self, app: &mut App) -> Result<(), ModuleBuildFailure> {
        // 编译生存预检要求目标 App 已有固定步时钟；runner 之后会按同一 60 Hz 写入。
        app.insert_resource(Time::<Fixed>::from_hz(COMPILED_SURVIVAL_HZ));
        let (params, mut restore_packet) = match &self.launch {
            CompiledSurvivalLaunch::New(options) => {
                let prepared = CoreGameBuilder::new(default_core_mods(), &BTreeMap::new())
                    .profile(COMPILED_SURVIVAL_PROFILE)
                    .try_prepare()
                    .map_err(|error| ModuleBuildFailure {
                        code: error.code().to_owned(),
                        message: format!("编译生存准备失败：{error}"),
                    })?;
                prepared
                    .install_compiled_survival_with_packages(
                        app,
                        &options.content_packages,
                        game_engine::simulation::Budget::default(),
                    )
                    .map_err(|error| ModuleBuildFailure {
                        code: error.code().to_owned(),
                        message: format!("编译生存装配失败：{error}"),
                    })?;
                (options.params(), None)
            }
            CompiledSurvivalLaunch::Restore(save) => {
                let mut packet =
                    packet::Packet::decode(save).map_err(|error| ModuleBuildFailure {
                        code: "compiled_survival.save_decode".to_owned(),
                        message: format!("编译生存快照解码失败：{error}"),
                    })?;
                let saved = frozen::take_from_snapshot(&mut packet.snapshot).map_err(|error| {
                    ModuleBuildFailure {
                        code: "compiled_survival.definition".to_owned(),
                        message: format!("编译生存冻结模拟定义无效：{error}"),
                    }
                })?;
                let host = compile_survival_from_frozen(
                    &saved.packages,
                    game_engine::simulation::Budget::default(),
                )
                .map_err(|error| ModuleBuildFailure {
                    code: "compiled_survival.definition".to_owned(),
                    message: format!("编译生存冻结模拟定义装配失败：{error}"),
                })?;
                if packet.snapshot.definition != host.simulation().simulation_identity_bytes() {
                    return Err(ModuleBuildFailure {
                        code: "compiled_survival.definition_mismatch".to_owned(),
                        message: "存档冻结模拟定义与当前运行时不兼容（定义身份不匹配）".to_string(),
                    });
                }
                let prepared = CoreGameBuilder::new(default_core_mods(), &BTreeMap::new())
                    .profile(COMPILED_SURVIVAL_PROFILE)
                    .try_prepare()
                    .map_err(|error| ModuleBuildFailure {
                        code: error.code().to_owned(),
                        message: format!("编译生存准备失败：{error}"),
                    })?;
                prepared
                    .install_compiled_survival_with_host(app, host)
                    .map_err(|error| ModuleBuildFailure {
                        code: error.code().to_owned(),
                        message: format!("编译生存装配失败：{error}"),
                    })?;
                (saved.params, Some(packet))
            }
        };
        let simulation = app
            .world()
            .get_resource::<CompiledSurvivalHost>()
            .ok_or_else(|| ModuleBuildFailure {
                code: "compiled_survival.missing_host".to_owned(),
                message: "编译生存装配后缺少 CompiledSurvivalHost".to_string(),
            })?
            .simulation()
            .clone();
        let config = params.streaming_config();
        local_world::install(app, config)?;
        (self.install)(app).map_err(|message| ModuleBuildFailure {
            code: "compiled_survival.plugin".into(),
            message,
        })?;
        let (dynamic, player_id) = if let Some(packet) = restore_packet.take() {
            let dynamic =
                local_world::restore(app, packet, config).map_err(|error| ModuleBuildFailure {
                    code: "compiled_survival.restore".to_owned(),
                    message: format!("编译生存快照恢复失败：{error}"),
                })?;
            let player_id =
                bind_local_player(app.world_mut()).map_err(|message| ModuleBuildFailure {
                    code: "compiled_survival.player_rebind".to_owned(),
                    message,
                })?;
            (dynamic, player_id)
        } else {
            let dynamic =
                DynamicWorld::bind_compiled(app.world_mut(), &simulation).map_err(|error| {
                    ModuleBuildFailure {
                        code: "compiled_survival.dynamic".to_owned(),
                        message: format!("编译生存动态字段绑定失败：{error}"),
                    }
                })?;
            let position = local_world::create(app.world_mut(), config)?;
            let player_id =
                spawn_compiled_player(app.world_mut(), position).map_err(|message| {
                    ModuleBuildFailure {
                        code: "compiled_survival.player_spawn".to_owned(),
                        message,
                    }
                })?;
            (dynamic, player_id)
        };
        // 先预检投影构造，避免插件 build 内的 expect 在后台线程 panic。
        LocalProjection::new(app.world_mut(), &simulation, &dynamic, LOCAL_OBSERVER).map_err(
            |error| ModuleBuildFailure {
                code: "compiled_survival.projection".to_owned(),
                message: format!("编译生存字段投影装配失败：{error}"),
            },
        )?;
        app.add_plugins(LocalProjectionPlugin::new(
            simulation,
            dynamic,
            LOCAL_OBSERVER,
        ));
        let bound = {
            let mut local = app.world_mut().resource_mut::<LocalProjection>();
            local.subscribe(player_id) && local.own(player_id)
        };
        if !bound {
            return Err(ModuleBuildFailure {
                code: "compiled_survival.projection_owner".to_owned(),
                message: "本地观察者订阅并绑定唯一玩家所有权失败".to_string(),
            });
        }
        // 复用标准字段发布接口并与桥共享同一字段单槽。
        crate::presentation::install_field_publish(app, self.field_slot.clone());
        app.insert_resource(backend::SaveEncoder(local_world::capture));
        if let Some(outputs) = &self.outputs {
            let tables = app.world().resource::<GameDefinition>().tables().clone();
            let _ = outputs.tables_tx.try_send(tables);
            let objects = app.world().resource::<ObjectTablesHandle>().clone();
            let _ = outputs.objects_tx.try_send(objects);
        }
        Ok(())
    }
}

fn spawn_compiled_player(world: &mut World, position: Vec3) -> Result<StableEntityId, String> {
    if !world.contains_resource::<StableIdAllocator>()
        || !world.contains_resource::<StableEntityIndex>()
    {
        return Err("编译生存玩家缺少稳定 ID 资源".to_string());
    }
    if !world.contains_resource::<SurvivalDefaults>() {
        return Err("编译生存玩家缺少 SurvivalDefaults".to_string());
    }
    let archetype = world
        .get_resource::<ActorRuntime>()
        .and_then(|runtime| runtime.archetype_id("player"))
        .ok_or_else(|| "编译生存玩家缺少 player 原型".to_string())?;

    let (entity, _) = world.spawn_stable((
        Transform::from_translation(position),
        Prototype::new(PROTOTYPE_PLAYER),
        LocalPlayer,
    ));
    if let Err(error) = crate::actor::attach_actor(world, entity, archetype) {
        world.despawn(entity);
        world
            .resource_mut::<StableEntityIndex>()
            .remove_by_entity(entity);
        return Err(format!("挂接编译生存玩家 Actor 失败：{error}"));
    }
    world
        .entity_mut(entity)
        .insert((PlayerInput::default(), Velocity { linear: Vec3::ZERO }));
    crate::gameplay::survival::attach_survival_if_enabled(world, entity);
    bind_local_player(world)
}

/// 新建和读档共用本地绑定。只补充运行期组件，保留玩家的逻辑状态。
fn bind_local_player(world: &mut World) -> Result<StableEntityId, String> {
    let entity = world
        .query_filtered::<Entity, With<LocalPlayer>>()
        .single(world)
        .map_err(|_| "编译生存世界必须恰好有一个本地玩家".to_owned())?;
    let id = *world
        .get::<StableEntityId>(entity)
        .ok_or_else(|| "本地玩家缺少稳定 ID".to_string())?;
    if id.0 == 0
        || world.get::<Prototype>(entity).map(|p| p.0) != Some(PrototypeId(PROTOTYPE_PLAYER))
        || world.get::<Transform>(entity).is_none()
        || world.get::<ExactHealth>(entity).is_none()
        || world.get::<Hunger>(entity).is_none()
        || world.get::<CoreRequiredPerception>(entity).is_none()
    {
        return Err("本地玩家身份或生存状态不完整".to_string());
    }
    world.spawn((
        InputSource { id: LOCAL_SOURCE },
        ControlsEntity { target: id },
    ));
    world.entity_mut(entity).insert((
        ControlledBy {
            source: LOCAL_SOURCE,
        },
        Size(None),
        PresentationState::idle(),
        PerceptionMask(LOCAL_PLAYER_PERCEPTION),
        AoiObserver::new(PLAYER_OBSERVER_RADIUS),
        MoveDirection::default(),
        LookDelta::default(),
        InputBuffer::default(),
        ActorInputCaps::default(),
        RenderHistory::<Snapshot>::predicted(HISTORY_CAPACITY),
        PresentedTransform::default(),
    ));
    Ok(id)
}

/// 独立启动编译生存后台 App。
///
/// 固定 60 Hz、流式地形、离线权威、仅内存；不读旧存档、不安装旧执行器，
/// 也不改变默认 [`run_bevy_backend`](super::run_bevy_backend) 入口。
pub fn run_bevy_backend_compiled_survival(
    ctrl_rx: Receiver<BevyControlMsg>,
    life_tx: Sender<FromBevy>,
    session: u64,
    bridge: ClientBridge,
) -> ExitCode {
    run_bevy_backend_compiled_survival_with_plugins(ctrl_rx, life_tx, session, bridge, None, |_| {
        Ok(())
    })
}

/// 在后台线程装配可信插件。`install` 在内置插件之后、新建或恢复世界之前执行。
/// 用 `app.init_resource` 设置新世界默认值，调用 [`register_save_module`] 注册编解码器。
/// 读档时须安装相同模块；注册失败会阻止 Started。保存使用 [`BevyControlMsg::CaptureSave`]。
pub fn run_bevy_backend_compiled_survival_with_plugins(
    ctrl_rx: Receiver<BevyControlMsg>,
    life_tx: Sender<FromBevy>,
    session: u64,
    bridge: ClientBridge,
    save: Option<Vec<u8>>,
    install: impl Fn(&mut App) -> Result<(), String> + Send + Sync + 'static,
) -> ExitCode {
    run_compiled_survival(
        ctrl_rx,
        life_tx,
        session,
        bridge,
        None,
        launch_from_save(save),
        Box::new(install),
    )
}

fn launch_from_save(save: Option<Vec<u8>>) -> CompiledSurvivalLaunch {
    match save {
        Some(bytes) => CompiledSurvivalLaunch::Restore(bytes),
        None => CompiledSurvivalLaunch::New(CompiledWorldOptions::default()),
    }
}

/// 与 [`run_bevy_backend_compiled_survival`] 相同，并在 `Started` 前回传真实会话表
/// 与已安装对象表句柄（供 Godot 候选会话切换）。
///
/// `save` 为 `None` 时新建会话；为 `Some(bytes)` 时必须解码为世界快照包并按
/// 检查点磁盘语义恢复到新会话，任何解码/校验/恢复错误都走 `ModuleBuildFailure`，
/// 不回退到新建玩家。
pub fn run_bevy_backend_compiled_survival_with_tables(
    ctrl_rx: Receiver<BevyControlMsg>,
    life_tx: Sender<FromBevy>,
    session: u64,
    bridge: ClientBridge,
    tables_tx: Sender<SessionTables>,
    objects_tx: Sender<ObjectTablesHandle>,
    save: Option<Vec<u8>>,
) -> ExitCode {
    run_bevy_backend_compiled_survival_with_tables_for_launch(
        ctrl_rx,
        life_tx,
        session,
        bridge,
        tables_tx,
        objects_tx,
        launch_from_save(save),
    )
}

/// 接受显式新建参数（API4 内容包与种子）或恢复存档的会话入口。
#[allow(clippy::too_many_arguments)]
pub fn run_bevy_backend_compiled_survival_with_tables_for_launch(
    ctrl_rx: Receiver<BevyControlMsg>,
    life_tx: Sender<FromBevy>,
    session: u64,
    bridge: ClientBridge,
    tables_tx: Sender<SessionTables>,
    objects_tx: Sender<ObjectTablesHandle>,
    launch: CompiledSurvivalLaunch,
) -> ExitCode {
    run_compiled_survival(
        ctrl_rx,
        life_tx,
        session,
        bridge,
        Some(CompiledSessionOutputs {
            tables_tx,
            objects_tx,
        }),
        launch,
        Box::new(|_| Ok(())),
    )
}

fn run_compiled_survival(
    ctrl_rx: Receiver<BevyControlMsg>,
    life_tx: Sender<FromBevy>,
    session: u64,
    bridge: ClientBridge,
    outputs: Option<CompiledSessionOutputs>,
    launch: CompiledSurvivalLaunch,
    install: InstallPlugins,
) -> ExitCode {
    let field_slot = bridge.field_frame_slot();
    backend::run_headless::<CoreSpec, _>(
        EngineConfig {
            runner_hz: COMPILED_SURVIVAL_HZ,
            fixed_hz: COMPILED_SURVIVAL_HZ,
        },
        CompiledSurvivalModule {
            field_slot,
            outputs,
            launch,
            install,
        },
        bridge,
        ctrl_rx,
        life_tx,
        session,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use game_engine::actor::ActorInstance;
    use game_engine::backend::BevyLifecycleMsg;
    use game_engine::definition::FieldValue;
    use game_engine::simulation::SimulationState;

    use crate::privacy::PerceptionMask;
    use crate::rules::{PreparedRules, RuleFault, RuleSaveSession, RuleTick};
    use crate::simulation_rules::frozen;
    use crate::simulation_rules::CompiledSurvivalHost;
    use crate::world::{ActivePlugins, StreamingWorldPlugin, WorldPlugin, WorldSeed};

    fn assert_no_legacy_runtime(app: &App) {
        let world = app.world();
        assert!(world.get_resource::<CompiledSurvivalHost>().is_some());
        assert!(world.get_resource::<SimulationState>().is_some());
        assert!(world.get_resource::<PreparedRules>().is_none());
        assert!(world.get_resource::<RuleTick>().is_none());
        assert!(world.get_resource::<RuleFault>().is_none());
        assert!(world.get_resource::<RuleSaveSession>().is_none());
        assert!(world
            .get_resource::<game_engine::save::SaveConfig>()
            .is_none());
        assert!(world
            .get_resource::<game_engine::save::SaveStore>()
            .is_none());
        assert!(!app.is_plugin_added::<game_engine::save::SavePlugin>());
        assert!(!app.is_plugin_added::<game_engine::save::PersistPlugin>());
        assert!(!app.is_plugin_added::<WorldPlugin>());
        assert!(!app.is_plugin_added::<StreamingWorldPlugin>());
        assert!(app.is_plugin_added::<crate::voxel::GameVoxelPlugin>());
        assert!(!app.is_plugin_added::<crate::voxel::terrain::TerrainPlugin>());
    }

    #[test]
    fn module_builds_compiled_streaming_world_with_real_player() {
        let (mut app, _) = build_compiled_app(7, None);
        if let Some(failure) = app.world().get_resource::<ModuleBuildFailure>() {
            panic!("编译生存模块装配失败 {}：{}", failure.code, failure.message);
        }
        let local = app.world().resource::<LocalProjection>();
        assert_eq!(local.observer(), LOCAL_OBSERVER);
        assert!(local.session().is_some(), "本地直通投影必须已建立会话");

        let active = app.world().resource::<ActivePlugins>().ids();
        for required in COMPILED_SURVIVAL_PROFILE {
            assert!(
                active.contains(required),
                "缺少固定 profile 插件 {required}"
            );
        }
        for legacy in [
            "world",
            "game_voxel",
            "terrain",
            "streaming",
            "voxel_mesh_refresh",
            "block_edit",
        ] {
            assert!(!active.contains(&legacy), "固定 profile 不得包含 {legacy}");
        }
        assert_no_legacy_runtime(&app);

        let world = app.world_mut();
        let player = single_local_player(world);
        let stable = *world
            .get::<StableEntityId>(player)
            .expect("真实玩家必须有稳定 ID");
        assert_ne!(stable.0, 0);
        {
            let index = world.resource::<StableEntityIndex>();
            assert_eq!(index.entity(stable), Some(player));
            assert_eq!(index.id(player), Some(stable));
        }
        let health = world.get::<ExactHealth>(player).expect("玩家生命初始化");
        assert_eq!((health.current, health.max), (100, 100));
        let hunger = world.get::<Hunger>(player).expect("玩家饥饿初始化");
        assert_eq!((hunger.current(), hunger.max()), (100, 100));
        assert_eq!(
            world.get::<PerceptionMask>(player).map(|mask| mask.0),
            Some(LOCAL_PLAYER_PERCEPTION)
        );
        assert_eq!(
            world
                .get::<CoreRequiredPerception>(player)
                .map(|required| required.0),
            Some(0b0100),
            "生存字段必须沿用既有权限位，不能裸奔"
        );
        assert!(world.get::<ActorInstance>(player).is_some());
        assert!(world.get::<ControlledBy>(player).is_some());
    }

    #[test]
    fn new_world_uses_and_freezes_native_core_package_without_legacy_rules() {
        let (mut app, _) = build_compiled_app(77, None);
        if let Some(failure) = app.world().get_resource::<ModuleBuildFailure>() {
            panic!("编译生存模块装配失败 {}：{}", failure.code, failure.message);
        }
        assert_no_legacy_runtime(&app);
        assert!(
            app.world().resource::<GameDefinition>().rules().is_none(),
            "正式新建不得准备旧 PreparedRules"
        );
        let host = app.world().resource::<CompiledSurvivalHost>();
        assert!(host
            .simulation()
            .rules()
            .rule(crate::simulation_rules::STARVATION_RULE_ID)
            .is_some());
        assert!(host
            .simulation()
            .rules()
            .rule(crate::simulation_rules::DEATH_RULE_ID)
            .is_some());

        let save = capture_save(&mut app);
        drop(app);
        let mut packet = packet::Packet::decode(&save).unwrap();
        let saved = frozen::take_from_snapshot(&mut packet.snapshot).unwrap();
        let core = saved
            .packages
            .packages
            .iter()
            .find(|package| package.trusted == Some(game_engine::modding::TrustedPackageKind::Core))
            .expect("冻结定义应包含宿主可信 core 包");
        let rules = core
            .files
            .iter()
            .find(|file| file.path == crate::simulation_rules::CORE_RULES_PATH)
            .expect("冻结定义应包含可信 core 规则文件");
        assert_eq!(
            rules.source,
            crate::simulation_rules::CORE_SURVIVAL_RULES,
            "冻结定义必须保存原生 API4 core 规则原文"
        );
        let engine = saved
            .packages
            .packages
            .iter()
            .find(|package| {
                package.trusted == Some(game_engine::modding::TrustedPackageKind::Engine)
            })
            .expect("冻结定义应包含宿主可信 engine 包");
        assert!(engine
            .files
            .iter()
            .any(|file| file.path == "data/identity.jsonc"));
    }

    #[test]
    fn real_headless_startup_reports_started_and_publishes_authorized_fields() {
        const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(45);
        let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
        let (life_tx, life_rx) = crossbeam_channel::unbounded();
        let (tables_tx, tables_rx) = crossbeam_channel::bounded(1);
        let (objects_tx, objects_rx) = crossbeam_channel::bounded(1);
        let bridge = ClientBridge::new(17);
        let worker_bridge = bridge.clone();
        let handle = std::thread::spawn(move || {
            run_bevy_backend_compiled_survival_with_tables(
                ctrl_rx,
                life_tx,
                17,
                worker_bridge,
                tables_tx,
                objects_tx,
                None,
            )
        });

        let first = life_rx
            .recv_timeout(LIFECYCLE_TIMEOUT)
            .expect("真实启动应回传生命周期消息");
        let started_ok = matches!(first.payload, BevyLifecycleMsg::Started);
        let tables = tables_rx.try_recv().ok();
        let objects = objects_rx.try_recv().ok();
        let mut frame = None;
        let mut field_frame = None;
        let deadline = Instant::now() + Duration::from_secs(45);
        while started_ok && Instant::now() < deadline {
            if frame.is_none() {
                frame = bridge.take_presentation_frame();
            }
            if let Some(candidate) = bridge.take_field_frame() {
                let has_hunger = candidate
                    .catalog
                    .entries()
                    .iter()
                    .any(|entry| entry.component == "core:hunger");
                if !candidate.is_clear() && has_hunger && !candidate.batch.samples.is_empty() {
                    field_frame = Some(candidate);
                }
            }
            if frame.is_some() && field_frame.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        let (reply, result) = crossbeam_channel::bounded(1);
        let _ = ctrl_tx.send(BevyControlMsg::Pause);
        let _ = ctrl_tx.send(BevyControlMsg::CaptureSave(reply));
        let paused = life_rx.recv_timeout(LIFECYCLE_TIMEOUT).ok();
        let save = result.recv_timeout(Duration::from_secs(5));
        let _ = ctrl_tx.send(BevyControlMsg::Shutdown);
        let stopped = life_rx.recv_timeout(LIFECYCLE_TIMEOUT).ok();
        let _ = handle.join();

        assert!(matches!(
            paused.map(|msg| msg.payload),
            Some(BevyLifecycleMsg::Paused)
        ));
        let bytes = save.expect("暂停时应能导出").expect("导出编译生存快照");
        let snapshot = packet::Packet::decode(&bytes).unwrap().snapshot;
        assert!(!snapshot.entities.is_empty());

        assert!(
            started_ok,
            "启动必须发送 Started，实际：{:?}",
            first.payload
        );
        let tables = tables.expect("Started 前必须回传真实会话表");
        assert!(tables.actions().lookup("jump").is_some());
        let objects = objects.expect("Started 前必须回传已安装对象表句柄");
        assert!(
            objects.current().is_some(),
            "Started 时对象表句柄必须已发布真实对象表"
        );
        let frame = frame.expect("真实启动后应发布表现帧");
        assert_eq!(frame.session, 17);
        let mut attached_entity = false;
        let mut visible_payload = false;
        let mut leaked_health = false;
        for command in frame.commands.iter() {
            match command {
                crate::presentation::PresentationCommand::Attach { id } if id.0 != 0 => {
                    attached_entity = true;
                }
                crate::presentation::PresentationCommand::Add { payload, .. }
                | crate::presentation::PresentationCommand::Update { payload, .. } => {
                    if matches!(payload, crate::presentation::SyncPayload::Health(_)) {
                        leaked_health = true;
                    } else {
                        visible_payload = true;
                    }
                }
                _ => {}
            }
        }
        assert!(attached_entity, "表现层必须附着真实玩家");
        assert!(visible_payload, "非隐私可见字段必须发布");
        assert!(
            !leaked_health,
            "本地玩家感知位为 0b0001，0b0100 门控的生命值不得发布"
        );
        let field_frame = field_frame.expect("桥字段单槽必须能取到 owner 授权字段帧");
        assert_eq!(field_frame.observer, LOCAL_OBSERVER);
        assert!(field_frame.session.is_some());
        assert!(field_frame.public_catalog_version.is_some());
        assert!(!field_frame.is_clear());
        assert!(
            matches!(
                stopped.map(|message| message.payload),
                Some(BevyLifecycleMsg::Stopped(0))
            ),
            "收到 Shutdown 后应正常停止"
        );
    }

    fn build_compiled_app(session: u64, save: Option<Vec<u8>>) -> (App, ClientBridge) {
        build_compiled_app_with_launch(session, launch_from_save(save))
    }

    fn build_compiled_app_with_launch(
        session: u64,
        launch: CompiledSurvivalLaunch,
    ) -> (App, ClientBridge) {
        let bridge = ClientBridge::new(session);
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(bridge.input.clone());
        app.insert_resource(bridge.slot.clone());
        app.insert_resource(bridge.events.clone());
        app.insert_resource(bridge.semantics.clone());
        app.insert_resource(crate::presentation::PresentationRuntime::with_session(
            session,
        ));
        CompiledSurvivalModule {
            field_slot: bridge.field_frame_slot(),
            outputs: None,
            launch,
            install: Box::new(|_| Ok(())),
        }
        .build(&mut app);
        (app, bridge)
    }

    fn single_local_player(world: &mut World) -> Entity {
        let mut query = world.query_filtered::<Entity, With<LocalPlayer>>();
        let players: Vec<_> = query.iter(world).collect();
        assert_eq!(players.len(), 1, "必须恰好有一个本地玩家");
        players[0]
    }

    #[test]
    fn exported_save_restores_into_new_session_and_rebinds_local_player() {
        let (mut source, _) = build_compiled_app(31, None);
        assert!(source
            .world()
            .get_resource::<ModuleBuildFailure>()
            .is_none());
        let source_id = {
            let world = source.world_mut();
            let player = single_local_player(world);
            let id = *world
                .get::<StableEntityId>(player)
                .expect("源玩家必须有稳定 ID");
            world.entity_mut(player).insert((
                Transform::from_xyz(3.0, 4.0, 5.0),
                ExactHealth {
                    current: 37,
                    max: 100,
                },
            ));
            id
        };
        let save = {
            let encode = source
                .world()
                .get_resource::<backend::SaveEncoder>()
                .expect("编译生存必须注册 SaveEncoder")
                .0;
            encode(source.world_mut()).expect("导出编译生存快照")
        };
        let snapshot = packet::Packet::decode(&save).unwrap().snapshot;
        assert!(!snapshot.entities.is_empty());
        assert!(snapshot
            .entities
            .iter()
            .any(|entity| entity.id == source_id));
        drop(source);

        let (mut restored, _) = build_compiled_app(32, Some(save));
        if let Some(failure) = restored.world().get_resource::<ModuleBuildFailure>() {
            panic!(
                "从导出快照恢复编译生存模块失败 {}：{}",
                failure.code, failure.message
            );
        }
        assert_no_legacy_runtime(&restored);
        let world = restored.world_mut();
        let player = single_local_player(world);
        assert_eq!(world.get::<StableEntityId>(player), Some(&source_id));
        assert_eq!(
            world
                .get::<ExactHealth>(player)
                .map(|health| (health.current, health.max)),
            Some((37, 100)),
            "恢复必须保留已落盘生命值而不是出生默认值"
        );
        assert_eq!(
            world.get::<Transform>(player).map(|pose| pose.translation),
            Some(Vec3::new(3.0, 4.0, 5.0))
        );
        assert_eq!(
            world.get::<PlayerInput>(player),
            Some(&PlayerInput::NONE),
            "读盘恢复不得重放瞬时按键"
        );
        assert_eq!(
            world
                .get::<ControlledBy>(player)
                .map(|controlled| controlled.source),
            Some(LOCAL_SOURCE)
        );
        let bindings: Vec<_> = {
            let mut query = world.query::<(&InputSource, &ControlsEntity)>();
            query
                .iter(world)
                .map(|(source, controls)| (source.id, controls.target))
                .collect()
        };
        assert_eq!(
            bindings,
            vec![(LOCAL_SOURCE, source_id)],
            "恢复后必须给唯一玩家重绑唯一本地输入源"
        );

        // 不进入快照的临时展示、感知与预测组件必须补回。
        assert!(world.get::<Size>(player).is_some());
        assert!(world.get::<PresentationState>(player).is_some());
        assert!(world.get::<PresentedTransform>(player).is_some());
        assert!(world.get::<PerceptionMask>(player).is_some());
        assert!(world.get::<AoiObserver>(player).is_some());
        assert!(world.get::<MoveDirection>(player).is_some());
        assert!(world.get::<LookDelta>(player).is_some());
        assert!(world.get::<InputBuffer>(player).is_some());
        assert!(world.get::<ActorInputCaps>(player).is_some());
        assert!(world.get::<RenderHistory<Snapshot>>(player).is_some());
        assert!(world.get::<ActorInstance>(player).is_some());
        assert!(world.get::<Hunger>(player).is_some());
        assert!(world
            .get_resource::<LocalProjection>()
            .is_some_and(|local| local.session().is_some()));

        // 恢复后的会话仍可再次导出，避免只验证单次捕获。
        let recaptured = {
            let encode = world
                .get_resource::<backend::SaveEncoder>()
                .expect("恢复后仍应注册 SaveEncoder")
                .0;
            encode(world).expect("恢复后再次导出")
        };
        let recaptured = packet::Packet::decode(&recaptured).unwrap().snapshot;
        assert_eq!(recaptured.entities, snapshot.entities);
        assert_eq!(recaptured.tick, snapshot.tick);
    }

    #[test]
    fn terrain_edit_survives_packet_and_missing_chunk_is_rejected() {
        use game_engine::body_key::BodyKey;
        use game_engine::voxel::{
            ChunkKey, MaxDepth, VoxOpsRead, VoxOpsWrite, VoxTree, VoxVolume, VoxelBox,
            VoxelDirtySet, VoxelInterner, CHUNK_DEPTH,
        };
        let (mut source, _) = build_compiled_app(50, None);
        let world = source.world_mut();
        let terrain = world
            .query_filtered::<Entity, With<VoxVolume>>()
            .single(world)
            .unwrap();
        let id = *world.get::<StableEntityId>(terrain).unwrap();
        let key = ChunkKey::new(-1, 2, 0);
        let position = IVec3::new(1, 2, 3);
        let mut tree = VoxTree::<u8>::new(MaxDepth::new(CHUNK_DEPTH));
        tree.set(
            world.resource_mut::<VoxelInterner>().inner_mut(),
            position,
            5,
        );
        world
            .get_mut::<VoxVolume>(terrain)
            .unwrap()
            .insert_chunk(key, tree);
        world.resource_mut::<VoxelDirtySet>().mark_edited_for(
            Some(BodyKey::from(id)),
            key,
            VoxelBox::FULL,
        );
        let bytes = local_world::capture(world).unwrap();
        drop(source);
        let mut packet = packet::Packet::decode(&bytes).unwrap();
        assert_eq!(packet.chunks.len(), 1);
        let (mut restored, _) = build_compiled_app(51, Some(bytes));
        let world = restored.world_mut();
        let terrain = world.resource::<StableEntityIndex>().entity(id).unwrap();
        let tree = world
            .get::<VoxVolume>(terrain)
            .unwrap()
            .get_chunk(&key)
            .unwrap();
        assert_eq!(
            tree.get(world.resource::<VoxelInterner>().inner(), position),
            Some(5)
        );
        assert_eq!(
            world
                .query::<&crate::gameplay::CameraFlag>()
                .iter(world)
                .count(),
            1
        );
        drop(restored);
        packet.chunks.clear();
        let (rejected, _) = build_compiled_app(52, Some(packet.encode().unwrap()));
        assert!(rejected.world().contains_resource::<ModuleBuildFailure>());
    }

    #[test]
    fn invalid_or_corrupted_save_fails_module_build_without_fallback_player() {
        let (mut decoded_app, _) = build_compiled_app(41, Some(b"not-a-snapshot".to_vec()));
        let failure = decoded_app
            .world()
            .get_resource::<ModuleBuildFailure>()
            .expect("非法字节必须返回 ModuleBuildFailure");
        assert_eq!(failure.code, "compiled_survival.save_decode");
        {
            let world = decoded_app.world_mut();
            let count = {
                let mut query = world.query_filtered::<Entity, With<LocalPlayer>>();
                query.iter(world).count()
            };
            assert_eq!(count, 0, "解码失败不得回退出生新玩家");
        }

        let (mut source, _) = build_compiled_app(42, None);
        let save = {
            let encode = source
                .world()
                .get_resource::<backend::SaveEncoder>()
                .expect("SaveEncoder")
                .0;
            encode(source.world_mut()).expect("导出")
        };
        let mut corrupted = packet::Packet::decode(&save).expect("解码");
        corrupted
            .snapshot
            .modules
            .push(game_engine::snapshot::ModuleSnapshot {
                id: "lab:unexpected".to_owned(),
                version: 1,
                payload: Vec::new(),
            });
        let corrupted = corrupted.encode().expect("编码含未知模块快照");

        let (mut rejected_app, _) = build_compiled_app(43, Some(corrupted));
        let failure = rejected_app
            .world()
            .get_resource::<ModuleBuildFailure>()
            .expect("未知模块必须返回 ModuleBuildFailure");
        assert_eq!(failure.code, "compiled_survival.restore");
        let world = rejected_app.world_mut();
        let count = {
            let mut query = world.query_filtered::<Entity, With<LocalPlayer>>();
            query.iter(world).count()
        };
        assert_eq!(count, 0, "恢复失败不得回退出生新玩家");
    }

    fn capture_save(app: &mut App) -> Vec<u8> {
        let encode = app
            .world()
            .get_resource::<backend::SaveEncoder>()
            .expect("编译生存必须注册 SaveEncoder")
            .0;
        encode(app.world_mut()).expect("导出编译生存快照")
    }

    fn local_player_count(app: &mut App) -> usize {
        let world = app.world_mut();
        let mut query = world.query_filtered::<Entity, With<LocalPlayer>>();
        query.iter(world).count()
    }

    static TEMP_PACKAGE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    struct TempLabPackage {
        path: PathBuf,
    }

    impl TempLabPackage {
        fn new(label: &str) -> Self {
            let sequence = TEMP_PACKAGE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "voxeldustry-compiled-survival-{}-{label}-{nanos}-{sequence}",
                std::process::id()
            ));
            let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../game-engine/tests/fixtures/incubator/lab");
            copy_dir_all(&fixture, &path).expect("复制 lab 夹具");
            Self { path }
        }

        fn path(&self) -> PathBuf {
            self.path.clone()
        }
    }

    impl Drop for TempLabPackage {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn copy_dir_all(source: &Path, target: &Path) -> std::io::Result<()> {
        fs::create_dir_all(target)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                copy_dir_all(&entry.path(), &target.join(entry.file_name()))?;
            } else if kind.is_file() {
                fs::copy(entry.path(), target.join(entry.file_name()))?;
            }
        }
        Ok(())
    }

    fn definition_field_default(app: &App, component: &str, field: &str) -> Option<FieldValue> {
        app.world()
            .resource::<CompiledSurvivalHost>()
            .simulation()
            .definition()
            .component(component)?
            .field(field)?
            .default
    }

    #[test]
    fn frozen_definition_restores_after_content_package_removed_or_modified() {
        let package = TempLabPackage::new("content");
        let options = CompiledWorldOptions {
            content_packages: vec![package.path()],
            seed: 0x5EED,
        };
        let (mut source, _) =
            build_compiled_app_with_launch(61, CompiledSurvivalLaunch::New(options));
        assert!(source
            .world()
            .get_resource::<ModuleBuildFailure>()
            .is_none());
        assert_eq!(source.world().resource::<WorldSeed>().0, 0x5EED);
        assert!(source
            .world()
            .resource::<CompiledSurvivalHost>()
            .simulation()
            .definition()
            .component("lab:thermal")
            .is_some());
        {
            let world = source.world_mut();
            let player = single_local_player(world);
            world.entity_mut(player).insert(ExactHealth {
                current: 23,
                max: 100,
            });
        }
        let save = capture_save(&mut source);
        drop(source);

        // 修改磁盘内容包后再恢复：旧存档必须继续使用冻结定义，新世界才使用新内容。
        let components = package.path().join("data/components.jsonc");
        let original = fs::read_to_string(&components).expect("读取夹具组件声明");
        let modified = original.replace("\"default\": 20000", "\"default\": 12345");
        assert_ne!(modified, original, "测试必须实际修改内容包");
        fs::write(&components, modified).expect("写入修改后的内容包");

        let (mut restored, _) = build_compiled_app(62, Some(save.clone()));
        assert!(restored
            .world()
            .get_resource::<ModuleBuildFailure>()
            .is_none());
        {
            let host = restored.world().resource::<CompiledSurvivalHost>();
            assert!(
                host.simulation()
                    .definition()
                    .component("lab:thermal")
                    .is_some(),
                "恢复必须保留存档内的普通内容包定义"
            );
            assert!(
                host.simulation().rules().rule("lab:heat").is_some(),
                "恢复必须保留存档内的普通内容包规则"
            );
        }
        assert_eq!(
            definition_field_default(&restored, "lab:thermal", "current_mc"),
            Some(FieldValue::I32(20_000)),
            "修改内容包不得影响已有存档"
        );
        assert_eq!(restored.world().resource::<WorldSeed>().0, 0x5EED);
        {
            let world = restored.world_mut();
            let player = single_local_player(world);
            assert_eq!(
                world.get::<ExactHealth>(player),
                Some(&ExactHealth {
                    current: 23,
                    max: 100
                })
            );
        }
        drop(restored);

        let (new_world, _) = build_compiled_app_with_launch(
            63,
            CompiledSurvivalLaunch::New(CompiledWorldOptions {
                content_packages: vec![package.path()],
                seed: 0x5EED,
            }),
        );
        assert!(new_world
            .world()
            .get_resource::<ModuleBuildFailure>()
            .is_none());
        assert_eq!(
            definition_field_default(&new_world, "lab:thermal", "current_mc"),
            Some(FieldValue::I32(12_345)),
            "新世界应使用修改后的内容包"
        );
        drop(new_world);

        // 移除原内容包后，存档仍能独立恢复。
        fs::remove_dir_all(package.path()).expect("移除内容包目录");
        let (restored_without_package, _) = build_compiled_app(64, Some(save));
        assert!(restored_without_package
            .world()
            .get_resource::<ModuleBuildFailure>()
            .is_none());
        assert!(
            restored_without_package
                .world()
                .resource::<CompiledSurvivalHost>()
                .simulation()
                .definition()
                .component("lab:thermal")
                .is_some(),
            "移除内容包后仍必须从存档定义恢复"
        );
        assert_eq!(
            restored_without_package.world().resource::<WorldSeed>().0,
            0x5EED
        );
    }

    #[test]
    fn different_world_seeds_persist_through_save_and_restore() {
        let mut saves = Vec::new();
        for (session, seed) in [(71, 0x1111), (72, 0x2222)] {
            let (mut source, _) = build_compiled_app_with_launch(
                session,
                CompiledSurvivalLaunch::New(CompiledWorldOptions {
                    content_packages: Vec::new(),
                    seed,
                }),
            );
            assert!(source
                .world()
                .get_resource::<ModuleBuildFailure>()
                .is_none());
            assert_eq!(source.world().resource::<WorldSeed>().0, seed);
            let save = capture_save(&mut source);
            let (restored, _) = build_compiled_app(session + 10, Some(save.clone()));
            assert!(restored
                .world()
                .get_resource::<ModuleBuildFailure>()
                .is_none());
            assert_eq!(
                restored.world().resource::<WorldSeed>().0,
                seed,
                "恢复必须保留每份存档自己的种子"
            );
            saves.push(save);
        }
        assert_ne!(saves[0], saves[1], "不同种子的存档不应相同");
    }

    #[test]
    fn incompatible_or_tampered_frozen_definition_fails_without_player() {
        let (mut source, _) = build_compiled_app(81, None);
        let save = capture_save(&mut source);
        drop(source);

        // 缺少冻结定义模块。
        let mut missing = packet::Packet::decode(&save).unwrap();
        missing
            .snapshot
            .modules
            .retain(|module| module.id != frozen::FROZEN_DEFINITION_MODULE_ID);
        let missing = missing.encode().unwrap();
        let (mut rejected, _) = build_compiled_app(82, Some(missing));
        let failure = rejected
            .world()
            .get_resource::<ModuleBuildFailure>()
            .expect("缺少冻结定义必须拒绝");
        assert_eq!(failure.code, "compiled_survival.definition");
        assert_eq!(local_player_count(&mut rejected), 0);

        // 篡改存档内可信 core 规则：不能凭存档可信标记通过，必须按宿主内置定义拒绝。
        let mut changed_rule = packet::Packet::decode(&save).unwrap();
        let module = changed_rule
            .snapshot
            .modules
            .iter_mut()
            .find(|module| module.id == frozen::FROZEN_DEFINITION_MODULE_ID)
            .expect("冻结定义模块");
        let mut saved = frozen::decode(&module.payload).unwrap();
        let mut replaced = false;
        for package in &mut saved.packages.packages {
            if package.trusted.is_none() {
                continue;
            }
            for file in &mut package.files {
                if file.path == "rules/survival.jsonc" {
                    let updated = file.source.replace("\"ticks\": 60", "\"ticks\": 59");
                    if updated != file.source {
                        file.source = updated;
                        replaced = true;
                    }
                }
            }
        }
        assert!(replaced, "必须实际修改冻结规则");
        module.payload = frozen::encode(&saved.packages, saved.params).unwrap();
        let changed_rule = changed_rule.encode().unwrap();
        let (mut rejected, _) = build_compiled_app(83, Some(changed_rule));
        let failure = rejected
            .world()
            .get_resource::<ModuleBuildFailure>()
            .expect("篡改可信内置定义必须拒绝");
        assert_eq!(failure.code, "compiled_survival.definition");
        assert!(
            failure.message.contains("可信"),
            "可信定义不匹配应明确说明：{}",
            failure.message
        );
        assert_eq!(local_player_count(&mut rejected), 0);

        // 篡改存档内普通内容包规则：信任边界放行冻结数据，但定义身份不匹配仍拒绝。
        let package = TempLabPackage::new("definition-mismatch");
        let (mut lab_source, _) = build_compiled_app_with_launch(
            85,
            CompiledSurvivalLaunch::New(CompiledWorldOptions {
                content_packages: vec![package.path()],
                seed: frozen::DEFAULT_WORLD_SEED,
            }),
        );
        assert!(lab_source
            .world()
            .get_resource::<ModuleBuildFailure>()
            .is_none());
        let lab_save = capture_save(&mut lab_source);
        drop(lab_source);
        let mut changed_lab = packet::Packet::decode(&lab_save).unwrap();
        let module = changed_lab
            .snapshot
            .modules
            .iter_mut()
            .find(|module| module.id == frozen::FROZEN_DEFINITION_MODULE_ID)
            .expect("冻结定义模块");
        let mut saved = frozen::decode(&module.payload).unwrap();
        let mut replaced = false;
        for frozen_package in &mut saved.packages.packages {
            if frozen_package.trusted.is_some() {
                continue;
            }
            for file in &mut frozen_package.files {
                if file.path == "rules/heat.jsonc" {
                    let updated = file.source.replace("\"ticks\": 5", "\"ticks\": 4");
                    if updated != file.source {
                        file.source = updated;
                        replaced = true;
                    }
                }
            }
        }
        assert!(replaced, "必须实际修改普通内容包规则");
        module.payload = frozen::encode(&saved.packages, saved.params).unwrap();
        let changed_lab = changed_lab.encode().unwrap();
        let (mut rejected, _) = build_compiled_app(86, Some(changed_lab));
        let failure = rejected
            .world()
            .get_resource::<ModuleBuildFailure>()
            .expect("定义身份不匹配必须拒绝");
        assert_eq!(failure.code, "compiled_survival.definition_mismatch");
        assert_eq!(local_player_count(&mut rejected), 0);

        // 存档注入越界文件路径：只作为标签校验，绝不可访问或当作可执行路径。
        let mut bad_path = packet::Packet::decode(&save).unwrap();
        let module = bad_path
            .snapshot
            .modules
            .iter_mut()
            .find(|module| module.id == frozen::FROZEN_DEFINITION_MODULE_ID)
            .expect("冻结定义模块");
        let mut saved = frozen::decode(&module.payload).unwrap();
        saved.packages.packages[0].files[0].path = "../escape.jsonc".to_string();
        module.payload = frozen::encode(&saved.packages, saved.params).unwrap();
        let bad_path = bad_path.encode().unwrap();
        let (mut rejected, _) = build_compiled_app(84, Some(bad_path));
        let failure = rejected
            .world()
            .get_resource::<ModuleBuildFailure>()
            .expect("越界路径必须拒绝");
        assert_eq!(failure.code, "compiled_survival.definition");
        assert_eq!(local_player_count(&mut rejected), 0);
    }

    #[test]
    fn invalid_content_package_reports_source_file_and_position_without_player() {
        let package = TempLabPackage::new("diagnostic");
        let components = package.path().join("data/components.jsonc");
        fs::write(
            &components,
            "{\n  \"components\": [{\n    { \"id\": \"lab:thermal\", \"type_id\": 7001, \"version\": 1, \"persist\": true, \"fields\": { \"value\": { \"id\": 1, \"type\": \"i32\", \"default\": } } }\n  ]\n}\n",
        )
        .expect("写入坏 JSONC 夹具");
        let (mut broken_app, _) = build_compiled_app_with_launch(
            91,
            CompiledSurvivalLaunch::New(CompiledWorldOptions {
                content_packages: vec![package.path()],
                seed: 0x5EED,
            }),
        );
        let failure = broken_app
            .world()
            .get_resource::<ModuleBuildFailure>()
            .expect("坏 JSONC 必须返回 ModuleBuildFailure");
        assert_eq!(failure.code, "compiled_survival.packages");
        assert!(
            failure.message.contains("lab/data/components.jsonc"),
            "诊断必须包含源文件：{}",
            failure.message
        );
        assert!(
            failure.message.contains("line 3"),
            "诊断必须包含 JSONC 行号：{}",
            failure.message
        );
        assert_eq!(
            local_player_count(&mut broken_app),
            0,
            "编译失败不得生成玩家"
        );
        drop(broken_app);

        fs::write(
            &components,
            r#"{"components":[{"id":"lab:thermal","type_id":7001,"version":1,"persist":true,"fields":{"value":{"id":1,"type":"i32","default":"bad"}}}]}"#,
        )
        .expect("写入坏字段夹具");
        let (mut invalid_field_app, _) = build_compiled_app_with_launch(
            92,
            CompiledSurvivalLaunch::New(CompiledWorldOptions {
                content_packages: vec![package.path()],
                seed: 0x5EED,
            }),
        );
        let failure = invalid_field_app
            .world()
            .get_resource::<ModuleBuildFailure>()
            .expect("非法字段必须返回 ModuleBuildFailure");
        assert_eq!(failure.code, "compiled_survival.packages");
        assert!(
            failure.message.contains("lab/data/components.jsonc"),
            "字段诊断必须包含源文件：{}",
            failure.message
        );
        assert!(
            failure
                .message
                .contains("components[0].fields.value.default"),
            "字段诊断必须包含字段位置：{}",
            failure.message
        );
        assert_eq!(local_player_count(&mut invalid_field_app), 0);
    }
}
