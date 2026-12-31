//! 内容预检与一次性安装。准备阶段不持有目标 App。
use std::{collections::BTreeMap, sync::Arc};

use bevy::prelude::*;
use game_engine::{
    actor::ActorRuntime,
    modding::{
        DataRegistry, ModError, ModParamsPlugin, ObjectLayers, ParamRecord, ParamTable,
        PreparedMods, WorldParamsFrozen,
    },
};

use super::{add_resolved_plugins, PrepareError, WorldBuildError};
use crate::{
    input::InputBindingPlan,
    mods::CoreMods,
    package::{PackageMod, RulePackages},
    rules::{identity::DefinitionModule, source, PreparedRules, RuleCheckpoint, SimulationRole},
    spec::{CoreSpec, SessionTables},
    static_data::{self, ObjectTableSources, ObjectTables},
    world::{
        default_plugin_selection, readonly_plugin_selection, resolve_plugins_for_role, ModuleRole,
        PluginEntry,
    },
};

pub mod compiled;
mod identity;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdentityEncoding {
    Canonical,
    LegacyJsonV1,
}

#[derive(Resource, Clone)]
pub struct GameDefinition(Arc<FrozenCore>);

struct FrozenCore {
    profile: Vec<&'static str>,
    objects: ObjectTables,
    params: Vec<ParamRecord>,
    tables: SessionTables,
    bindings: Option<InputBindingPlan>,
    rules: Option<PreparedRules>,
    data: DataRegistry,
    fingerprint: [u8; 32],
    legacy_fingerprint: [u8; 32],
    modules: Vec<DefinitionModule>,
    legacy_modules: Vec<DefinitionModule>,
    identity_encoding: IdentityEncoding,
}

impl GameDefinition {
    pub fn profile(&self) -> &[&'static str] {
        &self.0.profile
    }
    pub fn objects(&self) -> &ObjectTables {
        &self.0.objects
    }
    pub fn world_params(&self) -> &[ParamRecord] {
        &self.0.params
    }
    pub fn tables(&self) -> &SessionTables {
        &self.0.tables
    }
    pub fn bindings(&self) -> Option<&InputBindingPlan> {
        self.0.bindings.as_ref()
    }
    pub fn rules(&self) -> Option<&PreparedRules> {
        self.0.rules.as_ref()
    }
    pub fn data(&self) -> &DataRegistry {
        &self.0.data
    }
    /// 当前生效的定义指纹。旧 v3 存档恢复后保持其 legacy 编码，
    /// 新世界使用规范二进制编码。
    pub fn fingerprint(&self) -> [u8; 32] {
        match self.0.identity_encoding {
            IdentityEncoding::Canonical => self.0.fingerprint,
            IdentityEncoding::LegacyJsonV1 => self.0.legacy_fingerprint,
        }
    }
    /// 旧 v3 存档曾使用的确定性 JSON 元组指纹，仅用于兼容接入与明确迁移。
    pub fn legacy_fingerprint(&self) -> [u8; 32] {
        self.0.legacy_fingerprint
    }
    /// 当前恢复的世界是否为了保持既有 v3 存档字节兼容而使用 legacy 编码。
    pub fn uses_legacy_fingerprint(&self) -> bool {
        self.0.identity_encoding == IdentityEncoding::LegacyJsonV1
    }
    /// 可复用的分模块规范化身份记录（不含调用时才知的固定步长）。
    pub fn modules(&self) -> &[DefinitionModule] {
        match self.0.identity_encoding {
            IdentityEncoding::Canonical => &self.0.modules,
            IdentityEncoding::LegacyJsonV1 => &self.0.legacy_modules,
        }
    }
    /// 旧 v3 存档中的分模块身份记录（用于差异诊断或迁移工具）。
    pub fn legacy_modules(&self) -> &[DefinitionModule] {
        &self.0.legacy_modules
    }
}

#[derive(Default)]
pub struct CoreGameBuilder {
    mods: CoreMods,
    overrides: BTreeMap<String, i64>,
    selection: Option<Vec<String>>,
    sources: ObjectTableSources,
    read_only: bool,
    role: Option<ModuleRole>,
    offline_rules: Option<source::Options>,
}

impl CoreGameBuilder {
    pub fn new(mods: CoreMods, overrides: &BTreeMap<String, i64>) -> Self {
        Self {
            mods,
            overrides: overrides.clone(),
            ..Default::default()
        }
    }

    pub fn profile(mut self, selection: &[&str]) -> Self {
        self.selection = Some(selection.iter().map(|id| id.to_string()).collect());
        self
    }

    pub fn sources(mut self, sources: ObjectTableSources) -> Self {
        self.sources = sources;
        self
    }

    /// 只读是单向收紧：进入只读后，后续 `read_only(false)` 不得放宽。
    pub fn read_only(mut self, enabled: bool) -> Self {
        self.read_only |= enabled;
        self
    }

    /// 显式指定模块运行角色；未指定时普通装配按权威角色解析。
    /// 只读角色或 `read_only(true)` 始终固定为只读，不能被本方法放宽。
    pub fn role(mut self, role: ModuleRole) -> Self {
        if role == ModuleRole::ReadOnly {
            self.read_only = true;
        }
        self.role = Some(role);
        self
    }

    fn module_role(&self) -> ModuleRole {
        if self.read_only {
            ModuleRole::ReadOnly
        } else {
            self.role.unwrap_or(ModuleRole::Authority)
        }
    }

    /// 离线新世界显式选择。false 只启用死亡规则。持久化另由会话入口授权。
    pub fn offline_rules(self, survival: bool) -> Self {
        self.offline_rule_options(source::Options::survival(survival))
    }

    pub fn offline_rule_options(mut self, options: source::Options) -> Self {
        self.offline_rules = Some(options);
        self
    }

    pub fn prepare(self) -> Result<PreparedGame, WorldBuildError> {
        self.try_prepare().map_err(WorldBuildError::from)
    }

    /// 完整诊断入口：规则错误保留 R001–R010 码、来源位置与候选值。
    pub fn try_prepare(self) -> Result<PreparedGame, PrepareError> {
        self.try_prepare_with_rules(None)
    }

    /// `try_prepare` 的显式别名。
    pub fn prepare_detailed(self) -> Result<PreparedGame, PrepareError> {
        self.try_prepare()
    }

    /// 恢复独立的权威模拟。仅在所有定义和检查点都匹配后返回候选 App。
    /// 不负责载入地形、网络连接、输入设备或渲染资源。
    pub fn restore_simulation(
        self,
        archive: &game_engine::save::FrozenWorld,
    ) -> Result<App, WorldBuildError> {
        if self.module_role() != ModuleRole::Authority {
            return Err(ModError::Definition("权威模拟恢复不接受副本或只读角色".into()).into());
        }
        let (prepared, step) = self.prepare_frozen(archive)?;
        let mut candidate = App::new();
        candidate
            .add_plugins(MinimalPlugins)
            .insert_resource(Time::<Fixed>::from_duration(step));
        prepared.install(&mut candidate);
        RuleCheckpoint::restore_frozen(archive, candidate.world_mut())
            .map_err(ModError::Definition)?;
        Ok(candidate)
    }

    /// 严格复用已保存的程序和调度图。预检时不安装插件，不重新规划。
    pub(crate) fn prepare_frozen(
        self,
        archive: &game_engine::save::FrozenWorld,
    ) -> Result<(PreparedGame, std::time::Duration), WorldBuildError> {
        let read_only = self.module_role() == ModuleRole::ReadOnly;
        let (rules, step) =
            RuleCheckpoint::prepare_frozen(archive).map_err(ModError::Definition)?;
        let rules_id = rules.fingerprint();
        let mut prepared = self.prepare_with_rules(Some(rules))?;
        // 与 RuleCheckpoint 的 core.simulation.v1 编码一致；在调用任何安装钩子前
        // 拒绝对象表、参数、Actor 版本或 profile 漂移。legacy 只接受旧 JSON
        // 定义的精确匹配，绝不跳过比较。
        let canonical = simulation_identity(&rules_id, step, &prepared.definition().fingerprint());
        let legacy =
            simulation_identity(&rules_id, step, &prepared.definition().legacy_fingerprint());
        let matches_canonical = canonical == archive.definition_fingerprint;
        let matches_legacy = legacy == archive.definition_fingerprint;
        if !matches_canonical && !matches_legacy && !read_only {
            return Err(ModError::Definition("存档模拟定义指纹不匹配".into()).into());
        }
        if !matches_canonical && matches_legacy {
            prepared.select_legacy_identity();
        }
        Ok((prepared, step))
    }

    pub(crate) fn prepare_with_rules(
        self,
        saved: Option<PreparedRules>,
    ) -> Result<PreparedGame, WorldBuildError> {
        self.try_prepare_with_rules(saved)
            .map_err(WorldBuildError::from)
    }

    pub(crate) fn try_prepare_with_rules(
        self,
        saved: Option<PreparedRules>,
    ) -> Result<PreparedGame, PrepareError> {
        let role = self.module_role();
        let read_only = role == ModuleRole::ReadOnly;
        let selection: Vec<&str> = match &self.selection {
            Some(ids) => ids.iter().map(String::as_str).collect(),
            None if role == ModuleRole::ReadOnly => readonly_plugin_selection(),
            None => default_plugin_selection(),
        };
        // 角色校验由 plan_modules 沿显式选择与自动补齐的依赖闭包执行；
        // 只读下显式或间接选中的玩法插件都会以稳定错误码拒绝，不再静默装载。
        let entries = resolve_plugins_for_role(&selection, role).map_err(PrepareError::Profile)?;
        let profile: Vec<_> = entries.iter().map(|entry| entry.id).collect();
        let manifests = self.mods.manifests();
        let mut mods = self.mods.prepare().map_err(PrepareError::Mod)?;
        let mut params = ParamTable::resolve(&manifests, &self.overrides)
            .map_err(|error| PrepareError::Mod(ModError::from(error)))?;
        params.seal_world();
        let mut data = DataRegistry::new();
        let mut packages = mods.take_data_only::<PackageMod<CoreSpec>>();
        let mut layers = mods.declare(&mut data, &params);
        if let Some(extra) = packages.world().get_resource::<ObjectLayers>() {
            for layer in extra.iter() {
                layers.add(*layer);
            }
        }
        let objects = static_data::load_object_tables(&self.sources, &layers, 1)
            .map_err(|error| PrepareError::Mod(ModError::Definition(error)))?;
        let run_actor = !read_only && profile.contains(&"gameplay");
        let actor = (run_actor
            || packages
                .world()
                .contains_resource::<crate::package::InputPackages>())
        .then(crate::actor::build_runtime)
        .transpose()
        .map_err(|error| PrepareError::Mod(ModError::Definition(format!("Actor: {error:?}"))))?;
        let bindings = actor
            .as_ref()
            .map(|actor| InputBindingPlan::compile(&mods.actions, packages.world(), actor))
            .transpose()
            .map_err(|error| PrepareError::Mod(ModError::Definition(error)))?;
        let actor = actor.filter(|_| run_actor);
        let rules = match (saved, self.offline_rules) {
            (Some(_), Some(_)) => {
                return Err(PrepareError::Mod(ModError::Definition(
                    "读档不能覆盖已冻结规则".into(),
                )))
            }
            (Some(rules), None) => {
                if !read_only {
                    let missing = rules.binding_diagnostics(&profile);
                    if !missing.is_empty() {
                        return Err(PrepareError::Diagnostics(missing));
                    }
                }
                Some(rules)
            }
            (None, Some(options)) => Some(
                source::installed_with_options_for_profile(packages.world(), options, &profile)
                    .map_err(PrepareError::Diagnostics)?
                    .into_prepared(),
            ),
            _ => None,
        };
        let mut core = FrozenCore {
            profile,
            objects,
            data,
            bindings,
            rules,
            params: params.world_values(),
            tables: SessionTables::new(mods.actions.clone(), mods.payloads.clone()),
            fingerprint: [0; 32],
            legacy_fingerprint: [0; 32],
            modules: Vec::new(),
            legacy_modules: Vec::new(),
            identity_encoding: IdentityEncoding::Canonical,
        };
        let built = core.build_identity(&mods, &manifests, actor.is_some())?;
        core.fingerprint = built.fingerprint;
        core.legacy_fingerprint = built.legacy_fingerprint;
        core.modules = built.modules;
        core.legacy_modules = built.legacy_modules;
        Ok(PreparedGame {
            definition: GameDefinition(Arc::new(core)),
            entries,
            mods,
            params,
            actor,
            packages: packages.world_mut().remove_resource::<RulePackages>(),
            role,
        })
    }
}

fn simulation_identity(
    rules: &[u8; 32],
    step: std::time::Duration,
    definition: &[u8; 32],
) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(b"core.simulation.v1");
    hash.update(rules);
    hash.update(&step.as_nanos().to_le_bytes());
    hash.update(definition);
    *hash.finalize().as_bytes()
}

pub struct PreparedGame {
    definition: GameDefinition,
    entries: Vec<&'static PluginEntry>,
    mods: PreparedMods<CoreSpec>,
    params: ParamTable,
    actor: Option<ActorRuntime>,
    packages: Option<RulePackages>,
    role: ModuleRole,
}

impl PreparedGame {
    pub fn definition(&self) -> &GameDefinition {
        &self.definition
    }

    pub fn role(&self) -> ModuleRole {
        self.role
    }

    fn select_legacy_identity(&mut self) {
        let core = Arc::get_mut(&mut self.definition.0)
            .expect("prepared definition must be uniquely owned before install");
        core.identity_encoding = IdentityEncoding::LegacyJsonV1;
    }

    pub fn install(self, app: &mut App) -> u64 {
        self.try_install(app)
            .unwrap_or_else(|error| panic!("{error}"))
    }

    /// 角色冲突会在任何资源或插件写入前拒绝，冲突时目标 App 保持不变。
    pub fn try_install(self, app: &mut App) -> Result<u64, WorldBuildError> {
        let plan = role_install_plan(self.role, app.world())?;
        apply_role_install(plan, app);
        Ok(self.install_after_role(app))
    }

    fn install_after_role(self, app: &mut App) -> u64 {
        if let Some(actor) = self.actor {
            app.insert_resource(actor);
            app.insert_resource(
                self.definition
                    .bindings()
                    .expect("prepared actor bindings")
                    .clone(),
            );
        }
        // 编译生存宿主已插入时，冻结规则只作为准备期转换输入保留在
        // GameDefinition，不再把旧 PreparedRules 资源写入运行期 World。
        let compiled = app
            .world()
            .contains_resource::<crate::simulation_rules::CompiledSurvivalHost>();
        if let (false, Some(rules)) = (compiled, self.definition.rules()) {
            app.insert_resource(rules.clone());
        }
        if let Some(packages) = self.packages {
            app.insert_resource(packages);
        }
        static_data::install_frozen(app, self.definition.objects().clone());
        app.insert_resource(self.definition)
            .insert_resource(self.params)
            .insert_resource(WorldParamsFrozen(true))
            .add_plugins(ModParamsPlugin);
        let hash = self.mods.install(app, &mut DataRegistry::new());
        add_resolved_plugins(app, &self.entries);
        hash
    }
}

struct RoleInstallPlan {
    read_only_session: bool,
    role: Option<SimulationRole>,
}

/// 只读角色/会话优先于显式副本；显式副本与既有 ServerAuthority 冲突时
/// 在任何写入前拒绝。默认 Authority 兼容路径不覆盖 App 已有角色。
fn role_install_plan(role: ModuleRole, world: &World) -> Result<RoleInstallPlan, WorldBuildError> {
    let current = world.get_resource::<SimulationRole>().copied();
    let has_read_only_session = world.contains_resource::<crate::input::ReadOnlySession>();
    let replace_default = matches!(current, None | Some(SimulationRole::OfflineAuthority));
    match role {
        ModuleRole::Authority => Ok(RoleInstallPlan {
            read_only_session: false,
            role: None,
        }),
        ModuleRole::ReadOnly => Ok(RoleInstallPlan {
            read_only_session: true,
            role: replace_default.then_some(SimulationRole::ReadOnly),
        }),
        ModuleRole::Replica => {
            if has_read_only_session || current == Some(SimulationRole::ReadOnly) {
                return Ok(RoleInstallPlan {
                    read_only_session: true,
                    role: replace_default.then_some(SimulationRole::ReadOnly),
                });
            }
            if current == Some(SimulationRole::ServerAuthority) {
                return Err(ModError::Definition(
                    "simulation role conflict: explicit ClientReplica cannot override existing ServerAuthority"
                        .into(),
                )
                .into());
            }
            Ok(RoleInstallPlan {
                read_only_session: false,
                role: replace_default.then_some(SimulationRole::ClientReplica),
            })
        }
    }
}

fn apply_role_install(plan: RoleInstallPlan, app: &mut App) {
    if plan.read_only_session {
        app.insert_resource(crate::input::ReadOnlySession);
    }
    if let Some(role) = plan.role {
        app.insert_resource(role);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        gameplay::death::{DamageEvent, Deaths},
        input::ReadOnlySession,
        privacy::ExactHealth,
        rules::RuleTick,
        world::ActivePlugins,
    };
    use game_engine::identity::StableEntityId;

    fn minimal_app() -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(Time::<Fixed>::from_hz(60.0));
        app
    }

    fn install_death(role: Option<ModuleRole>, read_only: bool) -> App {
        let mut app = minimal_app();
        let mut builder = CoreGameBuilder::default()
            .profile(&["death"])
            .offline_rules(true);
        if let Some(role) = role {
            builder = builder.role(role);
        }
        builder
            .read_only(read_only)
            .prepare()
            .expect("death profile should prepare")
            .install(&mut app);
        app
    }

    #[test]
    fn read_only_builder_rejects_explicit_disallowed_profiles() {
        for profile in [&["gameplay"][..], &["block_edit"][..]] {
            let error = CoreGameBuilder::default()
                .read_only(true)
                .profile(profile)
                .prepare()
                .err()
                .expect("只读装配必须拒绝不允许的玩家插件");
            assert_eq!(error.code(), "profile.role_rejected");
        }
    }

    #[test]
    fn authority_builder_keeps_legitimate_play_profiles() {
        let prepared = CoreGameBuilder::default()
            .profile(&["gameplay"])
            .prepare()
            .expect("权威角色必须允许玩法插件");
        assert_eq!(prepared.definition().profile(), ["gameplay"].as_slice());
    }

    #[test]
    fn explicit_replica_sets_client_role_before_plugins_and_blocks_steps() {
        let mut app = install_death(Some(ModuleRole::Replica), false);
        assert_eq!(
            app.world().get_resource::<SimulationRole>(),
            Some(&SimulationRole::ClientReplica)
        );
        let entity = app
            .world_mut()
            .spawn((StableEntityId(1), ExactHealth::full(1)))
            .id();
        app.world_mut()
            .write_message(DamageEvent { entity, amount: 2 });
        app.world_mut().run_schedule(FixedUpdate);
        assert_eq!(app.world().get::<ExactHealth>(entity).unwrap().current, 1);
        assert_eq!(app.world().resource::<RuleTick>().0, 0);
        assert_eq!(app.world().resource::<Deaths>().count, 0);
    }

    #[test]
    fn default_authority_host_keeps_original_behavior() {
        let mut app = install_death(None, false);
        assert!(app.world().get_resource::<SimulationRole>().is_none());
        app.world_mut().run_schedule(FixedUpdate);
        assert_eq!(app.world().resource::<RuleTick>().0, 1);
    }

    #[test]
    fn read_only_role_and_flag_cannot_be_relaxed() {
        for builder in [
            CoreGameBuilder::default()
                .role(ModuleRole::ReadOnly)
                .read_only(false),
            CoreGameBuilder::default()
                .role(ModuleRole::ReadOnly)
                .read_only(false)
                .role(ModuleRole::Replica),
            CoreGameBuilder::default()
                .read_only(true)
                .role(ModuleRole::Replica),
            CoreGameBuilder::default()
                .role(ModuleRole::Replica)
                .read_only(true),
        ] {
            let error = builder
                .profile(&["gameplay"])
                .prepare()
                .err()
                .expect("只读约束不得被后续方法放宽");
            assert_eq!(error.code(), "profile.role_rejected");
        }

        let mut app = minimal_app();
        CoreGameBuilder::default()
            .role(ModuleRole::ReadOnly)
            .read_only(false)
            .profile(&["world"])
            .prepare()
            .expect("只读世界档可装配")
            .install(&mut app);
        assert!(app.world().contains_resource::<ReadOnlySession>());
        assert_eq!(
            app.world().get_resource::<SimulationRole>(),
            Some(&SimulationRole::ReadOnly)
        );
        assert!(app.world().get_resource::<ActorRuntime>().is_none());
        app.add_systems(FixedUpdate, |world: &World| {
            assert!(world.contains_resource::<ReadOnlySession>());
            assert!(!world.contains_resource::<ActorRuntime>());
        });
        app.world_mut().run_schedule(FixedUpdate);
    }

    #[test]
    fn default_authority_host_does_not_override_existing_network_role() {
        for role in [
            SimulationRole::ServerAuthority,
            SimulationRole::ClientReplica,
        ] {
            let mut app = minimal_app();
            app.insert_resource(role);
            CoreGameBuilder::default()
                .profile(&["death"])
                .prepare()
                .unwrap()
                .install(&mut app);
            assert_eq!(app.world().resource::<SimulationRole>(), &role);
        }
    }

    #[test]
    fn explicit_replica_conflicts_with_server_authority_without_world_changes() {
        let mut app = minimal_app();
        app.insert_resource(SimulationRole::ServerAuthority);
        let before = app.world().entities().len();
        let error = CoreGameBuilder::default()
            .profile(&["death"])
            .role(ModuleRole::Replica)
            .prepare()
            .unwrap()
            .try_install(&mut app)
            .unwrap_err();
        assert_eq!(error.code(), "mod.definition");
        assert_eq!(
            app.world().resource::<SimulationRole>(),
            &SimulationRole::ServerAuthority
        );
        assert!(app.world().get_resource::<GameDefinition>().is_none());
        assert!(app.world().get_resource::<ActivePlugins>().is_none());
        assert_eq!(app.world().entities().len(), before);
    }

    #[test]
    #[should_panic(expected = "simulation role conflict")]
    fn explicit_replica_install_asserts_on_conflicting_server_authority() {
        let mut app = minimal_app();
        app.insert_resource(SimulationRole::ServerAuthority);
        CoreGameBuilder::default()
            .profile(&["death"])
            .role(ModuleRole::Replica)
            .prepare()
            .unwrap()
            .install(&mut app);
    }

    #[test]
    fn read_only_takes_priority_over_explicit_replica() {
        for existing in [RoleInstallSeed::Session, RoleInstallSeed::Role] {
            let mut app = minimal_app();
            match existing {
                RoleInstallSeed::Session => {
                    app.insert_resource(ReadOnlySession);
                }
                RoleInstallSeed::Role => {
                    app.insert_resource(SimulationRole::ReadOnly);
                }
            }
            CoreGameBuilder::default()
                .profile(&["death"])
                .role(ModuleRole::Replica)
                .prepare()
                .unwrap()
                .install(&mut app);
            assert!(app.world().contains_resource::<ReadOnlySession>());
            assert_eq!(
                app.world().get_resource::<SimulationRole>(),
                Some(&SimulationRole::ReadOnly)
            );
        }
    }

    enum RoleInstallSeed {
        Session,
        Role,
    }
}
