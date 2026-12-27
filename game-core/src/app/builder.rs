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
    rules::{
        identity::{
            module_digest, DefinitionModule, IDENTITY_SECTION_SCHEMA, MODULE_ACTORS, MODULE_INPUT,
            MODULE_OBJECTS, MODULE_PARAMS, MODULE_PLUGINS,
        },
        source, PreparedRules, RuleCheckpoint,
    },
    spec::{CoreSpec, SessionTables},
    static_data::{self, ObjectTableSources, ObjectTables},
    world::{default_plugin_selection, resolve_plugins, PluginEntry},
};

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
    modules: Vec<DefinitionModule>,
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
    pub fn fingerprint(&self) -> [u8; 32] {
        self.0.fingerprint
    }
    /// 可复用的分模块规范化身份记录（不含调用时才知的固定步长）。
    pub fn modules(&self) -> &[DefinitionModule] {
        &self.0.modules
    }
}

#[derive(Default)]
pub struct CoreGameBuilder {
    mods: CoreMods,
    overrides: BTreeMap<String, i64>,
    selection: Option<Vec<String>>,
    sources: ObjectTableSources,
    read_only: bool,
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

    pub fn read_only(mut self, enabled: bool) -> Self {
        self.read_only = enabled;
        self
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
        let read_only = self.read_only;
        let (rules, step) = RuleCheckpoint::prepare_frozen(archive)
            .map_err(|error| ModError::Definition(error))?;
        let rules_id = rules.fingerprint();
        let prepared = self.prepare_with_rules(Some(rules))?;
        if !read_only {
            // 与 RuleCheckpoint 的 core.simulation.v1 编码一致；在调用任何安装钩子前
            // 拒绝对象表、参数、Actor 版本或 profile 漂移。
            let mut hash = blake3::Hasher::new();
            hash.update(b"core.simulation.v1");
            hash.update(&rules_id);
            hash.update(&step.as_nanos().to_le_bytes());
            hash.update(&prepared.definition().fingerprint());
            if hash.finalize().as_bytes() != &archive.definition_fingerprint {
                return Err(ModError::Definition("存档模拟定义指纹不匹配".into()).into());
            }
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
        let selection: Vec<&str> = match &self.selection {
            Some(ids) => ids.iter().map(String::as_str).collect(),
            None => default_plugin_selection(),
        };
        // 只读数据视图绝不装会推进模拟或结算的插件，无论调用方给出什么 profile。
        let selection: Vec<&str> = if self.read_only {
            let excluded = crate::world::readonly_excluded_plugins();
            selection
                .into_iter()
                .filter(|id| !excluded.contains(id))
                .collect()
        } else {
            selection
        };
        let entries = resolve_plugins(&selection).map_err(PrepareError::Profile)?;
        let profile: Vec<_> = entries.iter().map(|entry| entry.id).collect();
        let manifests = self.mods.manifests();
        let mut mods = self.mods.prepare().map_err(PrepareError::Mod)?;
        let mut params =
            ParamTable::resolve(&manifests, &self.overrides)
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
        let run_actor = !self.read_only && profile.contains(&"gameplay");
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
                if !self.read_only {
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
            modules: Vec::new(),
        };
        let (fingerprint, modules) = core.identity(&mods, actor.is_some())?;
        core.fingerprint = fingerprint;
        core.modules = modules;
        Ok(PreparedGame {
            definition: GameDefinition(Arc::new(core)),
            entries,
            mods,
            params,
            actor,
            packages: packages.world_mut().remove_resource::<RulePackages>(),
            read_only: self.read_only,
        })
    }
}

fn module_body<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, ModError> {
    serde_json::to_vec(value).map_err(|e| ModError::Definition(e.to_string()))
}

fn module_for(id: &str, body: &[u8]) -> DefinitionModule {
    DefinitionModule::new(
        id,
        IDENTITY_SECTION_SCHEMA,
        module_digest(id, IDENTITY_SECTION_SCHEMA, body),
    )
}

impl FrozenCore {
    // 仅编码有序的模拟输入；排除 Debug 参数、哈希索引、表现和运行期句柄。
    // 返回整体定义指纹与可复用的分模块记录；整体指纹的序列化元组保持不变。
    fn identity(
        &self,
        mods: &PreparedMods<CoreSpec>,
        actor: bool,
    ) -> Result<([u8; 32], Vec<DefinitionModule>), ModError> {
        use static_data::item::PlacedObject;
        let objects = &self.objects;
        let blocks: Vec<_> = objects.blocks().iter().map(|b| (b.slot, b)).collect();
        let biomes: Vec<_> = objects
            .biomes()
            .iter()
            .map(|b| {
                (
                    b.id.0,
                    &b.name,
                    b.base_height,
                    b.amplitude,
                    b.surface_block,
                    b.subsurface_block,
                    b.stone_block,
                )
            })
            .collect();
        let items: Vec<_> = objects
            .items()
            .iter()
            .map(|i| {
                let places = i.places.map(|p| match p {
                    PlacedObject::Block(id) => (0, u32::from(id)),
                    PlacedObject::VoxelObject(id) => (1, id),
                    PlacedObject::Entity(id) => (2, id.0),
                });
                (
                    i.id,
                    &i.name,
                    i.category.as_u8(),
                    i.sub_category.0,
                    i.tags.iter().map(|t| t.0).collect::<Vec<_>>(),
                    i.mass_grams,
                    i.stack_capacity_grams,
                    i.world_prototype.0,
                    i.version,
                    places,
                )
            })
            .collect();
        let actions: Vec<_> = mods
            .actions
            .table()
            .iter()
            .map(|a| (a.name, a.action.0, a.channel_bit))
            .collect();
        let params: Vec<_> = self
            .params
            .iter()
            .map(|p| (&p.key, p.ty, p.scale, p.value))
            .collect();
        let applied_mods: Vec<_> = mods
            .applied
            .mods
            .iter()
            .map(|m| (&m.id, m.version))
            .collect();
        let domains: Vec<_> = self
            .data
            .domains()
            .into_iter()
            .map(|domain| {
                (
                    domain,
                    self.data
                        .sorted(domain)
                        .into_iter()
                        .map(|e| (e.id, &e.name))
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        let bytes = serde_json::to_vec(&(
            "core-definition-v1",
            &self.profile,
            &applied_mods,
            &domains,
            actor.then_some("actor-v1"),
            self.bindings.as_ref().map(InputBindingPlan::fingerprint),
            &actions,
            &params,
            &blocks,
            &biomes,
            objects.entities(),
            &items,
            self.rules.as_ref().map(PreparedRules::fingerprint),
        ))
        .map_err(|e| ModError::Definition(e.to_string()))?;
        let fingerprint = *blake3::hash(&bytes).as_bytes();
        let objects_module = module_body(&(&blocks, &biomes, objects.entities(), &items))?;
        let params_module = module_body(&params)?;
        let input_module = module_body(&(
            &actions,
            self.bindings.as_ref().map(InputBindingPlan::fingerprint),
        ))?;
        let actors_module = module_body(&actor.then_some("actor-v1"))?;
        let plugins_module = module_body(&(&self.profile, &applied_mods, &domains))?;
        let mut modules = vec![
            module_for(MODULE_OBJECTS, &objects_module),
            module_for(MODULE_PARAMS, &params_module),
            module_for(MODULE_INPUT, &input_module),
            module_for(MODULE_ACTORS, &actors_module),
            module_for(MODULE_PLUGINS, &plugins_module),
        ];
        modules.sort_by(|a, b| a.id.cmp(&b.id));
        Ok((fingerprint, modules))
    }
}

pub struct PreparedGame {
    definition: GameDefinition,
    entries: Vec<&'static PluginEntry>,
    mods: PreparedMods<CoreSpec>,
    params: ParamTable,
    actor: Option<ActorRuntime>,
    packages: Option<RulePackages>,
    read_only: bool,
}

impl PreparedGame {
    pub fn definition(&self) -> &GameDefinition {
        &self.definition
    }

    pub fn install(self, app: &mut App) -> u64 {
        if self.read_only {
            app.insert_resource(crate::input::ReadOnlySession);
        }
        if let Some(actor) = self.actor {
            app.insert_resource(actor);
            app.insert_resource(
                self.definition
                    .bindings()
                    .expect("prepared actor bindings")
                    .clone(),
            );
        }
        if let Some(rules) = self.definition.rules() {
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
