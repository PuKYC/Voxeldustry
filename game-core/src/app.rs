//! CoreGame：game-core 的默认装配（GameModule<CoreSpec>）。
//!
//! 局域网 / 客户端 / 服务端是不同的 GameModule 组合；mod 可在其之上追加。

use std::collections::BTreeMap;

use bevy::prelude::*;

use game_engine::backend::GameModule;
use game_engine::{
    modding::ModError,
    rules::{BuildDiagnostic, BuildErrors},
};

use crate::mods::{default_core_mods, CoreMods};
use crate::spec::CoreSpec;
mod builder;
use crate::world::{ActivePlugins, PluginEntry, ProfileError};
pub use builder::{CoreGameBuilder, GameDefinition, PreparedGame};

/// 本游戏的默认插件组合。
pub struct CoreGame;

/// 世界装配失败：mod 应用失败，或 profile 插件解析失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorldBuildError {
    Mod(ModError),
    Profile(ProfileError),
}

impl WorldBuildError {
    /// 稳定错误码，供 Godot 侧按 code 分支处理。
    pub fn code(&self) -> &'static str {
        match self {
            WorldBuildError::Mod(error) => mod_error_code(error),
            WorldBuildError::Profile(error) => error.code(),
        }
    }
}

fn mod_error_code(error: &ModError) -> &'static str {
    match error {
        ModError::MissingDependency { .. } => "mod.missing_dependency",
        ModError::CircularDependency { .. } => "mod.circular_dependency",
        ModError::Conflict { .. } => "mod.conflict",
        ModError::ExclusiveGroup { .. } => "mod.exclusive_group",
        ModError::DuplicateId { .. } => "mod.duplicate_id",
        ModError::Param(_) => "mod.param",
        ModError::Actions(_) => "mod.actions",
        ModError::Presentation(_) => "mod.presentation",
        ModError::Definition(_) => "mod.definition",
    }
}

impl std::fmt::Display for WorldBuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WorldBuildError::Mod(error) => write!(f, "mod 装配失败：{error}"),
            WorldBuildError::Profile(error) => write!(f, "世界档插件解析失败：{error}"),
        }
    }
}

impl std::error::Error for WorldBuildError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            WorldBuildError::Mod(error) => Some(error),
            WorldBuildError::Profile(error) => Some(error),
        }
    }
}

impl From<ModError> for WorldBuildError {
    fn from(error: ModError) -> Self {
        WorldBuildError::Mod(error)
    }
}

impl From<ProfileError> for WorldBuildError {
    fn from(error: ProfileError) -> Self {
        WorldBuildError::Profile(error)
    }
}

/// 准备世界时的完整错误：规则诊断保持结构化，其余沿用既有错误类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrepareError {
    Diagnostics(BuildErrors),
    Mod(ModError),
    Profile(ProfileError),
}

impl PrepareError {
    /// 稳定错误码。规则错误直接使用 R001–R010 诊断码。
    pub fn code(&self) -> &'static str {
        match self {
            PrepareError::Diagnostics(errors) => errors.code(),
            PrepareError::Mod(error) => mod_error_code(error),
            PrepareError::Profile(error) => error.code(),
        }
    }

    pub fn diagnostics(&self) -> &[BuildDiagnostic] {
        match self {
            PrepareError::Diagnostics(errors) => errors.diagnostics(),
            PrepareError::Mod(_) | PrepareError::Profile(_) => &[],
        }
    }

    pub fn build_errors(&self) -> Option<&BuildErrors> {
        match self {
            PrepareError::Diagnostics(errors) => Some(errors),
            PrepareError::Mod(_) | PrepareError::Profile(_) => None,
        }
    }

    /// 兼容旧入口：规则诊断按 `mod.definition` 字符串错误暴露。
    pub fn into_world_build_error(self) -> WorldBuildError {
        self.into()
    }
}

impl std::fmt::Display for PrepareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PrepareError::Diagnostics(errors) => write!(f, "规则装配失败：{errors}"),
            PrepareError::Mod(error) => write!(f, "mod 装配失败：{error}"),
            PrepareError::Profile(error) => write!(f, "世界档插件解析失败：{error}"),
        }
    }
}

impl std::error::Error for PrepareError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            PrepareError::Diagnostics(errors) => Some(errors),
            PrepareError::Mod(error) => Some(error),
            PrepareError::Profile(error) => Some(error),
        }
    }
}

impl From<BuildErrors> for PrepareError {
    fn from(errors: BuildErrors) -> Self {
        PrepareError::Diagnostics(errors)
    }
}

impl From<ModError> for PrepareError {
    fn from(error: ModError) -> Self {
        PrepareError::Mod(error)
    }
}

impl From<ProfileError> for PrepareError {
    fn from(error: ProfileError) -> Self {
        PrepareError::Profile(error)
    }
}

impl From<PrepareError> for WorldBuildError {
    fn from(error: PrepareError) -> Self {
        match error {
            PrepareError::Diagnostics(errors) => {
                WorldBuildError::Mod(ModError::Definition(errors.to_string()))
            }
            PrepareError::Mod(error) => WorldBuildError::Mod(error),
            PrepareError::Profile(error) => WorldBuildError::Profile(error),
        }
    }
}

impl CoreGame {
    pub fn prepare(&self, builder: CoreGameBuilder) -> Result<PreparedGame, WorldBuildError> {
        builder.prepare()
    }

    /// 与 [`CoreGame::prepare`] 相同，但保留结构化规则诊断和稳定诊断码。
    pub fn try_prepare(&self, builder: CoreGameBuilder) -> Result<PreparedGame, PrepareError> {
        builder.try_prepare()
    }

    /// [`CoreGame::try_prepare`] 的显式别名，便于调用方表达“完整诊断”入口。
    pub fn prepare_detailed(&self, builder: CoreGameBuilder) -> Result<PreparedGame, PrepareError> {
        builder.prepare_detailed()
    }

    /// 装配默认插件，并应用 mod 集合与参数覆盖。
    ///
    /// 参数表在 mod `install` 之前插入，因此 mod 可以读取自己的参数；
    /// 世界参数在安装前冻结。返回 mod_set_hash。
    pub fn build_with_mods(
        &self,
        app: &mut App,
        mods: CoreMods,
        overrides: &BTreeMap<String, i64>,
    ) -> Result<u64, ModError> {
        let prepared = self
            .prepare(
                CoreGameBuilder::new(mods, overrides).read_only(
                    app.world()
                        .contains_resource::<crate::input::ReadOnlySession>(),
                ),
            )
            .map_err(|error| match error {
                WorldBuildError::Mod(error) => error,
                WorldBuildError::Profile(error) => ModError::Definition(error.to_string()),
            })?;
        Ok(prepared.install(app))
    }

    /// 按显式 profile 装配：先解析插件 id（依赖自动补齐），再应用 mod，
    /// 最后按拓扑序逐个装配插件。
    ///
    /// profile 解析在任何资源写入之前完成，因此未知 id / 缺依赖 / 环不会
    /// 留下半装配的 App。
    pub fn build_with_profile(
        &self,
        app: &mut App,
        mods: CoreMods,
        overrides: &BTreeMap<String, i64>,
        selection: &[&str],
    ) -> Result<u64, WorldBuildError> {
        let builder = CoreGameBuilder::new(mods, overrides)
            .profile(selection)
            .read_only(
                app.world()
                    .contains_resource::<crate::input::ReadOnlySession>(),
            );
        Ok(self.prepare(builder)?.install(app))
    }
}

fn add_resolved_plugins(app: &mut App, entries: &[&PluginEntry]) {
    for entry in entries {
        (entry.build)(app);
    }
    // 装配顺序必须原样留下来：存档要冻结它，读档要逐项比对。
    app.insert_resource(ActivePlugins::new(
        entries.iter().map(|entry| entry.id).collect(),
    ));
}

impl GameModule<CoreSpec> for CoreGame {
    fn build(&self, app: &mut App) {
        self.build_with_mods(app, default_core_mods(), &BTreeMap::new())
            .expect("默认 mod 集合与参数表必须有效");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gameplay::BlockEditConfig;
    use game_engine::modding::{
        Mod, ModManifest, ParamError, ParamScope, ParamSpec, ParamTable, ParamType,
        WorldParamsFrozen,
    };
    use game_engine::voxel::{VoxelDirtySet, VoxelInterner};
    use std::time::Duration;

    /// 默认装配必须能完整跑 Update / FixedUpdate：编辑插件与脏块刷新插件都
    /// 依赖体素资源，缺失时会在系统参数校验阶段 panic。
    #[test]
    fn core_game_builds_and_ticks() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(Time::<Fixed>::from_hz(60.0));
        app.insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
            Duration::from_millis(20),
        ));
        CoreGame.build(&mut app);
        app.finish();
        app.cleanup();

        assert!(app.world().get_resource::<VoxelInterner>().is_some());
        assert!(app.world().get_resource::<VoxelDirtySet>().is_some());
        assert!(app.world().get_resource::<BlockEditConfig>().is_some());

        for _ in 0..3 {
            app.update();
        }
    }

    static PARAM_MANIFEST: ModManifest = ModManifest {
        id: "test:param",
        version: 1,
        engine_api: 1,
        load_after: &[],
        load_after_optional: &[],
        conflicts: &[],
        exclusive_groups: &[],
        params: &[ParamSpec {
            key: "width",
            ty: ParamType::Int {
                min: 1,
                max: 9,
                step: 1,
            },
            default: 3,
            scope: ParamScope::World,
            group: "test",
            visible_if: None,
        }],
        actions: &[],
        presentation: &[],
    };

    struct ParamMod;

    impl Mod<CoreSpec> for ParamMod {
        fn manifest(&self) -> &'static ModManifest {
            &PARAM_MANIFEST
        }
    }

    #[test]
    fn build_with_profile_rejects_unknown_plugin_before_writing_anything() {
        let mut app = App::new();
        let entities_before = app.world().entities().len();
        let error = CoreGame
            .build_with_profile(&mut app, CoreMods::new(), &BTreeMap::new(), &["nope"])
            .expect_err("未知插件 id 必须被拒绝");
        assert_eq!(error.code(), "profile.unknown_plugin");
        assert_eq!(
            error,
            WorldBuildError::Profile(ProfileError::UnknownPlugin {
                id: "nope".to_string()
            })
        );
        assert!(app.world().get_resource::<ParamTable>().is_none());
        assert!(app
            .world()
            .get_resource::<crate::world::ActivePlugins>()
            .is_none());
        assert!(app.world().get_resource::<GameDefinition>().is_none());
        assert!(app
            .world()
            .get_resource::<crate::world::IslandRegistry>()
            .is_none());
        assert!(!app.is_plugin_added::<game_engine::modding::ModParamsPlugin>());
        assert_eq!(app.world().entities().len(), entities_before);
    }

    #[test]
    fn build_with_profile_only_installs_selected_plugins() {
        let mut app = App::new();
        CoreGame
            .build_with_profile(&mut app, CoreMods::new(), &BTreeMap::new(), &["world"])
            .expect("最小 profile 应能装配");
        assert!(app
            .world()
            .get_resource::<crate::world::IslandRegistry>()
            .is_some());
        assert!(app
            .world()
            .get_resource::<game_engine::voxel::VoxelInterner>()
            .is_none());
    }

    #[test]
    fn build_with_profile_validates_param_boundaries_before_install() {
        let key = "test:param.width";
        for value in [0, 1, 9, 10] {
            let mut app = App::new();
            let result = CoreGame.build_with_profile(
                &mut app,
                CoreMods::new().push(ParamMod),
                &BTreeMap::from([(key.to_owned(), value)]),
                &["world"],
            );
            if (1..=9).contains(&value) {
                result.unwrap();
                assert_eq!(
                    app.world().resource::<ParamTable>().get(key).unwrap().value,
                    value
                );
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.code(), "mod.param");
                assert_eq!(
                    error,
                    WorldBuildError::Mod(ModError::Param(ParamError::OutOfRange {
                        key: key.to_owned(),
                        value,
                    }))
                );
                assert!(!app.world().contains_resource::<ParamTable>());
                assert!(!app
                    .world()
                    .contains_resource::<crate::world::IslandRegistry>());
            }
        }
    }

    #[test]
    fn builder_installs_compiled_mod_defaults_into_param_table() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        let prepared = CoreGameBuilder::new(CoreMods::new().push(ParamMod), &BTreeMap::new())
            .profile(&["world"])
            .prepare()
            .expect("默认参数装配应成功");
        prepared.install(&mut app);
        assert_eq!(
            app.world()
                .resource::<ParamTable>()
                .get_mod("test:param", "width")
                .unwrap()
                .value,
            PARAM_MANIFEST.params[0].default,
            "编译期 mod 默认参数必须进入 ParamTable"
        );
        assert!(app.world().resource::<WorldParamsFrozen>().0);
    }

    #[test]
    fn core_game_applies_mod_params_and_freezes_world_scope() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(Time::<Fixed>::from_hz(60.0));
        app.insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
            Duration::from_millis(20),
        ));

        let mut overrides = BTreeMap::new();
        overrides.insert("test:param.width".to_string(), 7);
        let hash = CoreGame
            .build_with_mods(&mut app, CoreMods::new().push(ParamMod), &overrides)
            .expect("mod 装配应成功");
        assert_ne!(hash, 0, "mod_set_hash 必须非零");
        assert_eq!(
            app.world()
                .resource::<ParamTable>()
                .get_mod("test:param", "width")
                .unwrap()
                .value,
            7
        );

        app.finish();
        app.cleanup();
        app.update();

        assert!(app.world().resource::<WorldParamsFrozen>().0);
        let error = app
            .world_mut()
            .resource_mut::<ParamTable>()
            .set("test:param.width", 8, true)
            .unwrap_err();
        assert_eq!(
            error,
            ParamError::Frozen {
                key: "test:param.width".to_string()
            }
        );
    }
}
