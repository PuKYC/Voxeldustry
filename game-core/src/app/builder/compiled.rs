//! 显式选择编译生存宿主的装配入口（RFC §7.4 / M4、M9）。
//!
//! 默认 [`PreparedGame::install`](super::PreparedGame::install) 与 `CoreGame` 入口保持
//! 完全不变；只有调用 [`PreparedGame::install_compiled_survival`] /
//! [`PreparedGame::install_compiled_survival_with_packages`] 才会把已冻结的
//! [`PreparedRules`] 经 [`CompiledSurvivalHost::from_prepared`] 或
//! [`CompiledSurvivalHost::from_packages_with_prepared`] 转换为可信 API4 生存规则
//! （后者同时装载普通 API4 目录包），并在安装 `DeathPlugin` 之前插入宿主资源。
//!
//! 该入口是独立、无体素、仅权威的世界装配：
//! - 只接受包含 `gameplay`、`death`、`stable_id` 的非体素 profile；
//! - 拒绝只读、副本、旧房间、旧 world/streaming 保存、旧执行器和已安装资源/插件；
//! - 所有可在装配前发现的错误都在修改 `App` 之前返回，避免半装配和双权威；
//! - 不安装旧规则执行器、不把旧 [`PreparedRules`] 资源写入运行期 World，也不安装
//!   任何旧写盘会话；生存初值仍通过 [`SurvivalDefaults`] 交给既有出生链路。

use std::path::PathBuf;

use bevy::prelude::*;
use game_engine::{
    actor::{ActorRuntime, EngineActorPlugin},
    dynamic::DynamicWorld,
    identity::{StableEntityIndex, StableIdAllocator, StableIdPlugin},
    input::InputPlugin,
    modding::{AppliedModSet, ModParamsPlugin, ParamTable, ResolvedModPayloads, WorldParamsFrozen},
    save::{PersistPlugin, SaveConfig, SavePlugin, SaveStore},
    simulation::{Budget, HostRequestOutput, SimulationState},
    voxel::{VoxelDirtySet, VoxelInterner},
};

use super::PreparedGame;
use crate::{
    actor::CoreActorPlugin,
    app::GameDefinition,
    gameplay::{CameraPlugin, DeathPlugin, GameplayPlugin, MovementPlugin},
    input::{CoreActions, GameInputPlugin, InputBindingPlan, ReadOnlySession},
    package::RulePackages,
    prediction::PredictionPlugin,
    presentation::{PresentationEvent, PresentationPlugin, SyncPayload},
    rules::{
        PreparedRules, RuleFault, RuleSaveSession, RuleTick, SimulationRole, SurvivalDefaults,
    },
    simulation_rules::{
        packages::SurvivalPackagesError, CompiledSurvivalHost, SurvivalCompileError,
    },
    static_data::{ObjectTables, ObjectTablesHandle},
    world::{
        ActivePlugins, IslandRegistry, ModuleRole, SaveBlocked, SaveRoot, StreamingWorldPlugin,
        WorldLoadRejection, WorldLoadRejectionHandle, WorldPlugin, WorldRng, WorldSaveConfig,
        WorldSavePaths, WorldSavePlugin, WorldSaveStatus, WorldSeed,
    },
};

/// 首版允许的非体素 profile 插件。
const ALLOWED_PLUGINS: &[&str] = &[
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

/// 明确属于旧 world / streaming / 体素保存能力的插件，首版拒绝。
const LEGACY_WORLD_PLUGINS: &[&str] = &[
    "world",
    "game_voxel",
    "terrain",
    "streaming",
    "voxel_mesh_refresh",
    "block_edit",
];

/// 编译生存首版的最小依赖闭包。
const REQUIRED_PLUGINS: &[&str] = &["gameplay", "death", "stable_id"];

/// 显式编译生存安装失败。
///
/// 所有错误都发生在目标 `App` 被修改之前。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompiledSurvivalInstallError {
    /// 本地没有可用规则后端，或后端拒绝编译。
    Backend(String),
    /// `PreparedGame` 本身不是权威角色（只读或副本）。
    RoleRejected(ModuleRole),
    /// 目标 `App` 已处于只读会话。
    AppReadOnly,
    /// 目标 `App` 已带有非离线权威角色（只读、副本或旧房间服务器）。
    AppRoleRejected(SimulationRole),
    /// 检测到旧房间/网络角色装配。
    LegacyRoom(&'static str),
    /// 检测到旧 world / streaming / 体素状态。
    LegacyWorld(&'static str),
    /// 检测到旧写盘会话或旧存档插件/资源。
    LegacySaveSession(&'static str),
    /// 检测到旧规则执行器数据（可能造成双权威）。
    LegacyExecutor(&'static str),
    /// 目标 `App` 已有与本次安装冲突的资源。
    PreinstalledConflict(&'static str),
    /// 目标 `App` 已有与本次安装冲突的插件。
    PreinstalledPlugin(&'static str),
    /// profile 选中了首版不支持的插件。
    UnsupportedProfilePlugin(&'static str),
    /// profile 选中了旧 world/streaming/voxel 插件。
    UnsupportedLegacyWorldProfile(&'static str),
    /// profile 缺少必需插件或插件依赖。
    MissingDependency(&'static str),
    /// profile 内存在冲突插件。
    ProfileConflict {
        plugin: &'static str,
        conflict: &'static str,
    },
    /// `PreparedGame` 没有冻结的 `PreparedRules`。
    MissingFrozenRules,
    /// profile 包含 gameplay 却没有准备 Actor 运行时。
    MissingActorRuntime,
    /// 目标 `App` 缺少固定步时钟等运行依赖。
    MissingAppDependency(&'static str),
    /// 冻结规则无法转换为可信编译生存规则。
    Rules(SurvivalCompileError),
    /// 冻结规则与普通 API4 包目录无法共同编译为可信编译生存宿主。
    Packages(SurvivalPackagesError),
}

impl CompiledSurvivalInstallError {
    /// 稳定错误码，供上层按 code 分支处理。
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::RoleRejected(_) | Self::AppRoleRejected(_) => "compiled_survival.role_rejected",
            Self::AppReadOnly => "compiled_survival.read_only",
            Self::LegacyRoom(_) => "compiled_survival.legacy_room",
            Self::LegacyWorld(_) | Self::UnsupportedLegacyWorldProfile(_) => {
                "compiled_survival.legacy_world"
            }
            Self::LegacySaveSession(_) => "compiled_survival.legacy_save",
            Self::LegacyExecutor(_) => "compiled_survival.legacy_executor",
            Self::PreinstalledConflict(_) | Self::PreinstalledPlugin(_) => {
                "compiled_survival.conflict"
            }
            Self::UnsupportedProfilePlugin(_) => "compiled_survival.unsupported_profile",
            Self::MissingDependency(_) | Self::MissingAppDependency(_) => {
                "compiled_survival.missing_dependency"
            }
            Self::ProfileConflict { .. } => "compiled_survival.profile_conflict",
            Self::MissingFrozenRules => "compiled_survival.missing_rules",
            Self::MissingActorRuntime => "compiled_survival.missing_actor",
            Self::Backend(_) => "compiled_survival.backend",
            Self::Rules(_) => "compiled_survival.unsupported_rules",
            Self::Packages(_) => "compiled_survival.packages",
        }
    }
}

impl std::fmt::Display for CompiledSurvivalInstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RoleRejected(role) => write!(
                f,
                "编译生存显式安装要求权威角色，拒绝 {} 预装配",
                role.as_str()
            ),
            Self::AppReadOnly => write!(f, "只读会话不能安装编译生存权威宿主"),
            Self::AppRoleRejected(role) => write!(
                f,
                "目标 App 已带非离线权威角色 {role:?}，拒绝旧房间、只读或副本误装"
            ),
            Self::LegacyRoom(what) => write!(f, "拒绝在旧房间/网络装配上安装编译生存：{what}"),
            Self::LegacyWorld(what) => write!(f, "首版不支持旧 world/streaming 装配：{what}"),
            Self::LegacySaveSession(what) => {
                write!(f, "拒绝旧写盘会话与旧存档装配：{what}")
            }
            Self::LegacyExecutor(what) => {
                write!(f, "拒绝旧规则执行器或第二权威资源：{what}")
            }
            Self::PreinstalledConflict(what) => {
                write!(f, "目标 App 已预装冲突资源：{what}")
            }
            Self::PreinstalledPlugin(what) => {
                write!(f, "目标 App 已预装冲突插件：{what}")
            }
            Self::UnsupportedProfilePlugin(plugin) => {
                write!(f, "编译生存首版不支持 profile 插件 {plugin}")
            }
            Self::UnsupportedLegacyWorldProfile(plugin) => write!(
                f,
                "编译生存首版只支持无体素独立 profile，拒绝旧 world/streaming 插件 {plugin}"
            ),
            Self::MissingDependency(plugin) => {
                write!(f, "编译生存 profile 缺少必需插件或依赖：{plugin}")
            }
            Self::ProfileConflict { plugin, conflict } => {
                write!(f, "编译生存 profile 中 {plugin} 与 {conflict} 冲突")
            }
            Self::MissingFrozenRules => {
                write!(f, "PreparedGame 缺少已冻结 PreparedRules，无法显式编译生存")
            }
            Self::MissingActorRuntime => {
                write!(f, "gameplay profile 缺少已准备好的 ActorRuntime 依赖")
            }
            Self::MissingAppDependency(what) => {
                write!(f, "目标 App 缺少编译生存运行依赖：{what}")
            }
            Self::Backend(error) => write!(f, "本地模拟后端不可用：{error}"),
            Self::Rules(error) => write!(f, "冻结规则无法转换为可信编译生存规则：{error}"),
            Self::Packages(error) => {
                write!(f, "可信生存与普通 API4 包无法编译为编译生存宿主：{error}")
            }
        }
    }
}

impl std::error::Error for CompiledSurvivalInstallError {}

impl From<SurvivalCompileError> for CompiledSurvivalInstallError {
    fn from(error: SurvivalCompileError) -> Self {
        Self::Rules(error)
    }
}

impl From<SurvivalPackagesError> for CompiledSurvivalInstallError {
    fn from(error: SurvivalPackagesError) -> Self {
        Self::Packages(error)
    }
}

impl PreparedGame {
    /// 显式选择新版编译生存宿主安装（默认预算）。
    ///
    /// 这是 opt-in 入口，不改变 [`PreparedGame::install`](super::PreparedGame::install)
    /// 或任何默认 `CoreGame` 装配。准备阶段冻结的 [`PreparedRules`] 先经
    /// [`CompiledSurvivalHost::from_prepared`] 校验转换；目标 `App` 的所有可预检冲突
    /// 在写入任何资源或插件之前拒绝。
    pub fn install_compiled_survival(
        self,
        app: &mut App,
    ) -> Result<u64, CompiledSurvivalInstallError> {
        self.install_compiled_survival_with_budget(app, Budget::default())
    }

    /// 与 [`Self::install_compiled_survival`] 相同，但显式指定运行时预算。
    pub fn install_compiled_survival_with_budget(
        self,
        app: &mut App,
        budget: Budget,
    ) -> Result<u64, CompiledSurvivalInstallError> {
        self.preflight_compiled_survival(app)?;
        let rules = self
            .definition
            .rules()
            .ok_or(CompiledSurvivalInstallError::MissingFrozenRules)?;
        let host = CompiledSurvivalHost::from_prepared(rules, budget)?;
        let survival = rules.survival();
        self.commit_compiled_survival(app, host, survival)
    }

    /// 显式选择编译生存宿主，并同时装载可信生存包与普通 API4 包目录。
    ///
    /// 转换与包编译在修改目标 `App` 之前完成；角色、profile 与目标 `App` 预检复用
    /// [`Self::install_compiled_survival`] 的同一条路径，失败时不写入任何资源或插件。
    pub fn install_compiled_survival_with_packages(
        self,
        app: &mut App,
        directories: &[PathBuf],
        budget: Budget,
    ) -> Result<u64, CompiledSurvivalInstallError> {
        self.preflight_compiled_survival(app)?;
        let rules = self
            .definition
            .rules()
            .ok_or(CompiledSurvivalInstallError::MissingFrozenRules)?;
        let host = CompiledSurvivalHost::from_packages_with_prepared(rules, directories, budget)?;
        let survival = rules.survival();
        self.commit_compiled_survival(app, host, survival)
    }

    /// 使用调用方从存档冻结定义重新冻结得到的编译生存宿主安装。
    ///
    /// 恢复路径不复用当前内容包或内置规则；仅复用同一 profile、Actor、对象表与
    /// 目标 App 预检。宿主必须在写入前完成编译，失败不修改目标 `App`。
    pub(crate) fn install_compiled_survival_with_host(
        self,
        app: &mut App,
        host: CompiledSurvivalHost,
        survival: bool,
    ) -> Result<u64, CompiledSurvivalInstallError> {
        self.preflight_compiled_survival_without_rules(app)?;
        self.commit_compiled_survival(app, host, survival)
    }

    /// 预检与宿主编译全部成功后的一次性提交；失败路径不会走到这里。
    fn commit_compiled_survival(
        self,
        app: &mut App,
        host: CompiledSurvivalHost,
        survival: bool,
    ) -> Result<u64, CompiledSurvivalInstallError> {
        game_engine::simulation::prepare_backend(app, host.simulation())
            .map_err(|error| CompiledSurvivalInstallError::Backend(error.to_string()))?;
        // 先插入宿主资源，确保随后安装的 DeathPlugin 捕获新版宿主并跳过旧
        // rules::install，且 PreparedGame::install 不再写入旧 PreparedRules 资源；
        // 再复用 PreparedGame.install 安装其余资源/插件。
        app.insert_resource(host);
        if survival {
            app.init_resource::<SurvivalDefaults>();
        }
        Ok(self.install(app))
    }

    fn preflight_compiled_survival(&self, app: &App) -> Result<(), CompiledSurvivalInstallError> {
        self.preflight_compiled_profile()?;
        preflight_compiled_app(app, self.definition.profile())
    }

    fn preflight_compiled_survival_without_rules(
        &self,
        app: &App,
    ) -> Result<(), CompiledSurvivalInstallError> {
        self.preflight_compiled_profile_with_rules(false)?;
        preflight_compiled_app(app, self.definition.profile())
    }

    fn preflight_compiled_profile(&self) -> Result<(), CompiledSurvivalInstallError> {
        self.preflight_compiled_profile_with_rules(true)
    }

    fn preflight_compiled_profile_with_rules(
        &self,
        require_rules: bool,
    ) -> Result<(), CompiledSurvivalInstallError> {
        let role = self.role();
        if role != ModuleRole::Authority {
            return Err(CompiledSurvivalInstallError::RoleRejected(role));
        }
        let profile = self.definition.profile();
        for &plugin in profile {
            if LEGACY_WORLD_PLUGINS.contains(&plugin) {
                return Err(CompiledSurvivalInstallError::UnsupportedLegacyWorldProfile(
                    plugin,
                ));
            }
            if !ALLOWED_PLUGINS.contains(&plugin) {
                return Err(CompiledSurvivalInstallError::UnsupportedProfilePlugin(
                    plugin,
                ));
            }
        }
        for &required in REQUIRED_PLUGINS {
            if !profile.contains(&required) {
                return Err(CompiledSurvivalInstallError::MissingDependency(required));
            }
        }
        for entry in &self.entries {
            if !entry.available {
                return Err(CompiledSurvivalInstallError::UnsupportedProfilePlugin(
                    entry.id,
                ));
            }
            if let Some(dep) = entry.requires.iter().find(|dep| !profile.contains(*dep)) {
                return Err(CompiledSurvivalInstallError::MissingDependency(dep));
            }
            if let Some(conflict) = entry.conflicts.iter().find(|id| profile.contains(*id)) {
                return Err(CompiledSurvivalInstallError::ProfileConflict {
                    plugin: entry.id,
                    conflict,
                });
            }
        }
        if self.actor.is_none() {
            return Err(CompiledSurvivalInstallError::MissingActorRuntime);
        }
        if require_rules && self.definition.rules().is_none() {
            return Err(CompiledSurvivalInstallError::MissingFrozenRules);
        }
        Ok(())
    }
}

fn preflight_compiled_app(
    app: &App,
    profile: &[&'static str],
) -> Result<(), CompiledSurvivalInstallError> {
    let world = app.world();
    if world.contains_resource::<ReadOnlySession>() {
        return Err(CompiledSurvivalInstallError::AppReadOnly);
    }
    if let Some(role) = world.get_resource::<SimulationRole>() {
        if *role != SimulationRole::OfflineAuthority {
            return Err(CompiledSurvivalInstallError::AppRoleRejected(*role));
        }
    }

    #[cfg(feature = "net")]
    {
        if app.is_plugin_added::<crate::net::CoreNetSharedPlugin>()
            || app.is_plugin_added::<crate::net::CoreNetServerPlugin>()
            || app.is_plugin_added::<crate::net::CoreNetClientPlugin>()
        {
            return Err(CompiledSurvivalInstallError::LegacyRoom(
                "Replicon/RuleRoom 网络插件",
            ));
        }
    }

    if world.contains_resource::<RuleSaveSession>() {
        return Err(CompiledSurvivalInstallError::LegacySaveSession(
            "RuleSaveSession",
        ));
    }
    if app.is_plugin_added::<SavePlugin>()
        || app.is_plugin_added::<WorldSavePlugin>()
        || app.is_plugin_added::<PersistPlugin>()
    {
        return Err(CompiledSurvivalInstallError::LegacySaveSession(
            "旧 SavePlugin/WorldSavePlugin/PersistPlugin",
        ));
    }
    if app.is_plugin_added::<WorldPlugin>()
        || app.is_plugin_added::<StreamingWorldPlugin>()
        || app.is_plugin_added::<crate::voxel::GameVoxelPlugin>()
        || app.is_plugin_added::<crate::voxel::terrain::TerrainPlugin>()
    {
        return Err(CompiledSurvivalInstallError::LegacyWorld(
            "旧 WorldPlugin/StreamingWorldPlugin/体素插件",
        ));
    }

    macro_rules! reject_resource {
        ($ty:ty, $variant:ident, $what:literal) => {
            if world.contains_resource::<$ty>() {
                return Err(CompiledSurvivalInstallError::$variant($what));
            }
        };
    }

    // 旧写盘/旧世界资源：即使插件未登记为已添加，也拒绝带旧持久化配置的候选 App。
    reject_resource!(SaveRoot, LegacySaveSession, "SaveRoot");
    reject_resource!(WorldSaveConfig, LegacySaveSession, "WorldSaveConfig");
    reject_resource!(WorldSavePaths, LegacySaveSession, "WorldSavePaths");
    reject_resource!(WorldSaveStatus, LegacySaveSession, "WorldSaveStatus");
    reject_resource!(SaveConfig, LegacySaveSession, "SaveConfig");
    reject_resource!(SaveStore, LegacySaveSession, "SaveStore");
    reject_resource!(SaveBlocked, LegacySaveSession, "SaveBlocked");
    reject_resource!(WorldLoadRejection, LegacyWorld, "WorldLoadRejection");
    reject_resource!(
        WorldLoadRejectionHandle,
        LegacyWorld,
        "WorldLoadRejectionHandle"
    );
    reject_resource!(
        crate::world::streaming::WorldLoadReport,
        LegacyWorld,
        "WorldLoadReport"
    );
    reject_resource!(IslandRegistry, LegacyWorld, "IslandRegistry");
    reject_resource!(WorldSeed, LegacyWorld, "WorldSeed");
    reject_resource!(WorldRng, LegacyWorld, "WorldRng");
    reject_resource!(
        crate::voxel::terrain::TerrainMode,
        LegacyWorld,
        "TerrainMode"
    );
    reject_resource!(VoxelInterner, LegacyWorld, "VoxelInterner");
    reject_resource!(VoxelDirtySet, LegacyWorld, "VoxelDirtySet");

    // 仅绑定 DynamicWorld 但尚未安装 SimulationState 的 World 同样会与随后
    // simulation::install 的定义绑定冲突并触发 DeathPlugin panic，必须在写入前拒绝。
    if DynamicWorld::has_binding(world) {
        return Err(CompiledSurvivalInstallError::PreinstalledConflict(
            "DynamicWorld",
        ));
    }

    // 预装冲突：PreparedGame.install 会写入的资源或旧/新执行器资源。
    reject_resource!(
        CompiledSurvivalHost,
        PreinstalledConflict,
        "CompiledSurvivalHost"
    );
    reject_resource!(SimulationState, PreinstalledConflict, "SimulationState");
    reject_resource!(HostRequestOutput, PreinstalledConflict, "HostRequestOutput");
    reject_resource!(RuleTick, LegacyExecutor, "RuleTick");
    reject_resource!(RuleFault, LegacyExecutor, "RuleFault");
    reject_resource!(PreparedRules, LegacyExecutor, "PreparedRules");
    reject_resource!(GameDefinition, PreinstalledConflict, "GameDefinition");
    reject_resource!(ActivePlugins, PreinstalledConflict, "ActivePlugins");
    reject_resource!(ActorRuntime, PreinstalledConflict, "ActorRuntime");
    reject_resource!(InputBindingPlan, PreinstalledConflict, "InputBindingPlan");
    reject_resource!(RulePackages, PreinstalledConflict, "RulePackages");
    reject_resource!(SurvivalDefaults, PreinstalledConflict, "SurvivalDefaults");
    reject_resource!(ObjectTables, PreinstalledConflict, "ObjectTables");
    reject_resource!(
        ObjectTablesHandle,
        PreinstalledConflict,
        "ObjectTablesHandle"
    );
    reject_resource!(WorldParamsFrozen, PreinstalledConflict, "WorldParamsFrozen");
    reject_resource!(ParamTable, PreinstalledConflict, "ParamTable");
    reject_resource!(
        game_engine::input::ResolvedActions,
        PreinstalledConflict,
        "ResolvedActions"
    );
    reject_resource!(
        ResolvedModPayloads,
        PreinstalledConflict,
        "ResolvedModPayloads"
    );
    reject_resource!(AppliedModSet, PreinstalledConflict, "AppliedModSet");
    reject_resource!(StableIdAllocator, PreinstalledConflict, "StableIdAllocator");
    reject_resource!(StableEntityIndex, PreinstalledConflict, "StableEntityIndex");

    if app.is_plugin_added::<ModParamsPlugin>() {
        return Err(CompiledSurvivalInstallError::PreinstalledPlugin(
            "ModParamsPlugin",
        ));
    }
    if app.is_plugin_added::<DeathPlugin>() {
        return Err(CompiledSurvivalInstallError::PreinstalledPlugin(
            "DeathPlugin",
        ));
    }
    if app.is_plugin_added::<GameplayPlugin>() {
        return Err(CompiledSurvivalInstallError::PreinstalledPlugin(
            "GameplayPlugin",
        ));
    }
    if app.is_plugin_added::<game_engine::sim::EngineSetPlugin>() {
        return Err(CompiledSurvivalInstallError::PreinstalledPlugin(
            "EngineSetPlugin",
        ));
    }
    if app.is_plugin_added::<CoreActorPlugin>() || app.is_plugin_added::<EngineActorPlugin>() {
        return Err(CompiledSurvivalInstallError::PreinstalledPlugin(
            "Actor 插件",
        ));
    }
    if app.is_plugin_added::<StableIdPlugin>() {
        return Err(CompiledSurvivalInstallError::PreinstalledPlugin(
            "StableIdPlugin",
        ));
    }
    // 后台 runner 会在插件安装前预注入 bridge.input.clone() 作为输入暂存区；
    // InputPlugin 只 init_resource::<InputStaging> 而不覆盖已有资源，因此单独
    // InputStaging 资源不是预装冲突，仅已安装 Input 插件仍拒绝。
    if profile.contains(&"input")
        && (app.is_plugin_added::<GameInputPlugin>()
            || app.is_plugin_added::<InputPlugin<CoreActions>>())
    {
        return Err(CompiledSurvivalInstallError::PreinstalledPlugin(
            "Input 插件",
        ));
    }
    if profile.contains(&"presentation")
        && (app.is_plugin_added::<PresentationPlugin>()
            || app.is_plugin_added::<
                game_engine::presentation::EnginePresentationPlugin<
                    SyncPayload,
                    PresentationEvent,
                >,
            >())
    {
        return Err(CompiledSurvivalInstallError::PreinstalledPlugin(
            "Presentation 插件",
        ));
    }
    if profile.contains(&"spatial")
        && app.is_plugin_added::<game_engine::spatial::SpatialPlugin<
            bevy::prelude::GlobalTransform,
            game_engine::spatial::Size,
        >>()
    {
        return Err(CompiledSurvivalInstallError::PreinstalledPlugin(
            "Spatial 插件",
        ));
    }
    if profile.contains(&"aoi")
        && app.is_plugin_added::<game_engine::aoi::AoIPlugin<bevy::prelude::GlobalTransform>>()
    {
        return Err(CompiledSurvivalInstallError::PreinstalledPlugin("AoI 插件"));
    }
    if profile.contains(&"movement") && app.is_plugin_added::<MovementPlugin>() {
        return Err(CompiledSurvivalInstallError::PreinstalledPlugin(
            "MovementPlugin",
        ));
    }
    if profile.contains(&"camera") && app.is_plugin_added::<CameraPlugin>() {
        return Err(CompiledSurvivalInstallError::PreinstalledPlugin(
            "CameraPlugin",
        ));
    }
    if profile.contains(&"prediction")
        && (app.is_plugin_added::<PredictionPlugin>()
            || app.is_plugin_added::<game_engine::rollback::RollbackPlugin>())
    {
        return Err(CompiledSurvivalInstallError::PreinstalledPlugin(
            "PredictionPlugin/RollbackPlugin",
        ));
    }
    if world.get_resource::<Time<Fixed>>().is_none() {
        return Err(CompiledSurvivalInstallError::MissingAppDependency(
            "Time<Fixed>",
        ));
    }

    Ok(())
}
