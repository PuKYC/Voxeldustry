//! 动态过滤查询接口：按规则在安装期绑定 Bevy `QueryBuilder` 访问并安全解码。
//!
//! 查询通过 `QueryParamBuilder`、`QueryBuilder::ref_id` / `with_id` 与
//! `FilteredEntityRef` 构建：查询所需但未读字段的组件只声明存在，读取字段的组件声明
//! 读访问，`StableEntityId` 始终作为原生身份读取。公开 API 只提供封闭查询系统参数，
//! 不暴露 `FilteredEntityRef` 或原始字节读取入口，避免跨 World 同编号引用被误解码。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use bevy::ecs::component::{Component, ComponentId};
use bevy::ecs::entity::Entity;
use bevy::ecs::query::QueryBuilder;
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{
    Local, LocalBuilder, ParamBuilder, Query, QueryParamBuilder, Res, SystemParam,
    SystemParamBuilder,
};
use bevy::ecs::world::{FilteredEntityRef, FromWorld, World, WorldId};

use crate::definition::{
    ActionPlan, ConditionPlan, FieldId, FieldValue as DefinitionFieldValue, RulePlan, StableTypeId,
    ValueExpr, ENGINE_IDENTITY_TYPE_ID,
};
use crate::identity::StableEntityId;

use super::super::layout::{self, StoragePlan};
use super::super::{ActiveBinding, DynamicError, DynamicValue, DynamicWorld, Schema};
use super::LocalComponent;

#[derive(Clone, Copy)]
enum ReadComponentKind {
    Dynamic,
    NativeIdentity,
    Native,
}

#[derive(Clone)]
struct ReadComponentPlan {
    type_id: StableTypeId,
    local: LocalComponent,
    fields: Vec<FieldId>,
    kind: ReadComponentKind,
}

#[derive(Clone)]
struct RequiredComponentPlan {
    local: LocalComponent,
}

struct ReadPlan {
    schema: Arc<Schema>,
    required_components: Vec<StableTypeId>,
    read_components: Vec<ReadComponentPlan>,
    required_only: Vec<RequiredComponentPlan>,
    identity_local: LocalComponent,
    identity_type: StableTypeId,
}

impl ReadPlan {
    fn configure(
        &self,
        builder: &mut QueryBuilder<'_, FilteredEntityRef<'static, 'static>>,
        excluded_markers: &[ComponentId],
    ) {
        for component in &self.read_components {
            component.local.declare_query_read(builder);
        }
        for component in &self.required_only {
            component.local.declare_query_required(builder);
        }
        for &marker in excluded_markers {
            builder.without_id(marker);
        }
    }
}

/// World 私有的宿主强类型排除标记配置。
///
/// 每个标记在登记它的 `World` 内解析为 `ComponentId`，并与 `WorldId` 一同保存；
/// 查询只在 schema 与配置属于同一 `World` 时应用这些编号，避免跨 World 同编号
/// 组件被误排除。配置不进入冻结定义、逻辑快照或运行时状态。
#[derive(Resource)]
struct QueryExclusionMarkers {
    world_id: WorldId,
    markers: Vec<ComponentId>,
}

impl QueryExclusionMarkers {
    fn register<T: Component>(world: &mut World) {
        let world_id = world.id();
        let marker = world.register_component::<T>();
        if world.contains_resource::<Self>() {
            let mut config = world.resource_mut::<Self>();
            if config.world_id != world_id {
                config.world_id = world_id;
                config.markers.clear();
            }
            if !config.markers.contains(&marker) {
                config.markers.push(marker);
            }
        } else {
            world.insert_resource(Self {
                world_id,
                markers: vec![marker],
            });
        }
    }

    fn resolve(world: &World) -> Result<Vec<ComponentId>, DynamicError> {
        let Some(config) = world.get_resource::<Self>() else {
            return Ok(Vec::new());
        };
        if config.world_id != world.id()
            || config
                .markers
                .iter()
                .any(|&marker| world.components().get_info(marker).is_none())
        {
            return Err(DynamicError::CrossWorld);
        }
        Ok(config.markers.clone())
    }
}

/// 规则读取查询描述，绑定当前 `DynamicWorld` schema 与组件访问集合。
#[derive(Clone)]
pub struct RuleReadQuery {
    plan: Arc<ReadPlan>,
    excluded_markers: Arc<Vec<ComponentId>>,
}

impl RuleReadQuery {
    /// 规则实际要求的组件集合（含始终需要的 `StableEntityId`）。
    pub fn required_components(&self) -> impl Iterator<Item = StableTypeId> + '_ {
        self.plan.required_components.iter().copied()
    }

    /// 向 Bevy 声明读访问的组件集合（含 `StableEntityId`）。
    pub fn read_components(&self) -> impl Iterator<Item = StableTypeId> + '_ {
        self.plan.read_components.iter().map(|c| c.type_id)
    }

    /// 向 Bevy 声明读取的字段集合。
    pub fn read_fields(&self) -> impl Iterator<Item = (StableTypeId, FieldId)> + '_ {
        self.plan.read_components.iter().flat_map(|component| {
            component
                .fields
                .iter()
                .map(move |&field| (component.type_id, field))
        })
    }

    /// 在安装查询系统前冻结当前 `World` 中登记的宿主强类型排除标记。
    ///
    /// 未登记任何标记时得到空排除集合；配置属于其他 `World` 或其中的组件编号
    /// 不属于当前 `World` 时以 [`DynamicError::CrossWorld`] 拒绝，不静默套用错误
    /// 编号。冻结结果仍与 schema 的 `WorldId` 绑定，跨 World 构建继续被拒绝。
    pub fn with_world_exclusion_markers(mut self, world: &World) -> Result<Self, DynamicError> {
        if world.id() != self.plan.schema.world_id {
            return Err(DynamicError::CrossWorld);
        }
        self.excluded_markers = Arc::new(QueryExclusionMarkers::resolve(world)?);
        Ok(self)
    }

    pub(crate) fn frozen_exclusion_markers(&self) -> &[ComponentId] {
        self.excluded_markers.as_slice()
    }

    /// 生成供 Bevy 系统安装的封闭查询参数构造器。
    ///
    /// 构造器在 `build_state` 时核对目标 `WorldId`；跨 World 构建不会获得任何组件访问，
    /// 且 `RuleReadParam` 的读取方法会返回 [`DynamicError::CrossWorld`]。
    /// 冻结的宿主排除标记通过 `QueryBuilder::without_id` 加入过滤，过滤发生在
    /// 解码与 `readings_bounded` 计数之前。
    pub fn param_builder(
        &self,
    ) -> impl SystemParamBuilder<RuleReadParam<'static, 'static>> + 'static {
        let plan = self.plan.clone();
        let excluded_markers = Arc::clone(&self.excluded_markers);
        let valid = Arc::new(AtomicBool::new(true));
        let configure_valid = Arc::clone(&valid);
        let configure_plan = Arc::clone(&plan);
        let query: QueryParamBuilder<
            Box<dyn FnOnce(&mut QueryBuilder<FilteredEntityRef<'static, 'static>>)>,
        > = QueryParamBuilder::new_box(move |builder| {
            if builder.world().id() != configure_plan.schema.world_id {
                configure_valid.store(false, Ordering::Relaxed);
                return;
            }
            let live_markers = match QueryExclusionMarkers::resolve(builder.world()) {
                Ok(markers) => markers,
                Err(_) => {
                    configure_valid.store(false, Ordering::Relaxed);
                    return;
                }
            };
            let mut markers = excluded_markers.as_ref().clone();
            for marker in live_markers {
                if !markers.contains(&marker) {
                    markers.push(marker);
                }
            }
            configure_plan.configure(builder, &markers);
        });
        RuleReadParamBuilder {
            query,
            state: LocalBuilder(QueryPlanState {
                plan: Some(plan),
                valid,
            }),
            world_id: ParamBuilder,
            active: ParamBuilder,
        }
    }
}

struct QueryPlanState {
    plan: Option<Arc<ReadPlan>>,
    valid: Arc<AtomicBool>,
}

impl FromWorld for QueryPlanState {
    fn from_world(_world: &mut World) -> Self {
        Self {
            plan: None,
            valid: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// 安全读取查询系统参数；只能通过 [`RuleReadQuery::param_builder`] 配置访问集合。
#[derive(SystemParam)]
#[system_param(builder)]
pub struct RuleReadParam<'w, 's> {
    query: Query<'w, 's, FilteredEntityRef<'static, 'static>>,
    state: Local<'s, QueryPlanState>,
    world_id: WorldId,
    active: Option<Res<'w, ActiveBinding>>,
}

/// 单条匹配实体的已解码读取结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleReadRow {
    pub entity: Entity,
    pub stable_id: StableEntityId,
    pub fields: BTreeMap<(StableTypeId, FieldId), DynamicValue>,
}

impl RuleReadParam<'_, '_> {
    fn checked_plan(&self) -> Result<&ReadPlan, DynamicError> {
        let plan = self.state.plan.as_ref().ok_or(DynamicError::CrossWorld)?;
        if !self.state.valid.load(Ordering::Relaxed) || self.world_id != plan.schema.world_id {
            return Err(DynamicError::CrossWorld);
        }
        let Some(active) = self.active.as_ref() else {
            return Err(DynamicError::StaleBinding);
        };
        if !Arc::ptr_eq(&active.schema, &plan.schema) {
            return Err(DynamicError::StaleBinding);
        }
        Ok(plan)
    }

    /// 收集当前查询匹配实体的解码结果，按 `StableEntityId` 升序返回。
    pub fn readings(&self) -> Result<Vec<RuleReadRow>, DynamicError> {
        self.readings_bounded(usize::MAX)
    }

    /// 按预算收集读取结果；超过 `limit` 时在解码或分配多余结果前返回结构化错误。
    pub fn readings_bounded(&self, limit: usize) -> Result<Vec<RuleReadRow>, DynamicError> {
        let plan = self.checked_plan()?;
        let world_id = self.world_id;
        let mut rows = Vec::new();
        let mut seen_ids = BTreeSet::new();
        for entity_ref in &self.query {
            if rows.len() >= limit {
                return Err(DynamicError::QueryBudgetExceeded { limit });
            }
            let stable_id = plan
                .identity_local
                .filtered_identity(world_id, &entity_ref)
                .ok_or(DynamicError::MissingComponent {
                    type_id: plan.identity_type,
                })?;
            if stable_id.0 == 0 {
                return Err(DynamicError::InvalidStableEntityId);
            }
            if !seen_ids.insert(stable_id.0) {
                return Err(DynamicError::DuplicateStableEntityId(stable_id));
            }
            let mut fields = BTreeMap::new();
            for component in &plan.read_components {
                match component.kind {
                    ReadComponentKind::NativeIdentity => {
                        let value = DynamicValue::StableEntityId(stable_id);
                        for &field_id in &component.fields {
                            fields.insert((component.type_id, field_id), value);
                        }
                    }
                    ReadComponentKind::Native => {
                        let registry = plan.schema.native_registry().ok_or(
                            DynamicError::MissingNativeBinding {
                                type_id: component.type_id,
                            },
                        )?;
                        for &field_id in &component.fields {
                            let value = registry
                                .read_filtered(component.type_id, entity_ref, field_id)
                                .ok_or(DynamicError::NativeReadFailed {
                                    type_id: component.type_id,
                                    field: field_id,
                                })?;
                            let value = match value {
                                DefinitionFieldValue::I32(value) => DynamicValue::I32(value),
                                DefinitionFieldValue::Bool(value) => DynamicValue::Bool(value),
                            };
                            fields.insert((component.type_id, field_id), value);
                        }
                    }
                    ReadComponentKind::Dynamic => {
                        let binding = plan
                            .schema
                            .components
                            .get(&component.type_id)
                            .ok_or(DynamicError::UnknownComponent(component.type_id))?;
                        let StoragePlan::Dynamic(layout) = &binding.storage else {
                            return Err(DynamicError::InvalidDefinition(format!(
                                "组件 {} 不是动态布局",
                                component.type_id
                            )));
                        };
                        let decoded = component
                            .local
                            .filtered_bytes(world_id, &entity_ref, |bytes| {
                                let mut values = Vec::with_capacity(component.fields.len());
                                for &field_id in &component.fields {
                                    let field = layout.fields.get(&field_id).ok_or(
                                        DynamicError::UnknownField {
                                            type_id: component.type_id,
                                            field: field_id,
                                        },
                                    )?;
                                    values.push((
                                        field_id,
                                        layout::decode_field(
                                            field,
                                            component.type_id,
                                            field_id,
                                            bytes,
                                        )?,
                                    ));
                                }
                                Ok::<_, DynamicError>(values)
                            })
                            .ok_or(DynamicError::MissingComponent {
                                type_id: component.type_id,
                            })??;
                        for (field_id, value) in decoded {
                            fields.insert((component.type_id, field_id), value);
                        }
                    }
                }
            }
            rows.push(RuleReadRow {
                entity: entity_ref.id(),
                stable_id,
                fields,
            });
        }
        rows.sort_by_key(|row| (row.stable_id.0, row.entity));
        Ok(rows)
    }
}

impl DynamicWorld {
    /// 在 `world` 安装模拟运行时前登记一个强类型宿主排除标记。
    ///
    /// 之后为该 `World` 冻结的 [`RuleReadQuery`] 会通过 `QueryBuilder::without_id`
    /// 排除带此标记组件的实体；同一类型重复登记幂等，未登记时查询行为不变。
    /// 配置只属于传入的 `World`（记录 `WorldId` 并解析该 World 的 `ComponentId`），
    /// 不会泄漏到其它 `World`。登记应发生在安装前，且不会进入冻结定义或快照；
    /// 恢复或重建 App 的宿主须在再次安装前重新登记。
    /// 局限：它只缩小规则读查询的观察/求值范围（排除实体不占读取/求值预算）；
    /// 运行时身份普查与主体预算仍按未过滤的稳定身份普查计数，存档校验也按原始
    /// 实体集合工作，宿主其它系统需自行使用对应过滤条件。
    pub fn register_query_exclusion_marker<T: Component>(world: &mut World) {
        QueryExclusionMarkers::register::<T>(world);
    }

    /// 按编译规则计划创建过滤查询描述：字段读取来自条件与动作地址。
    pub fn rule_read_query(&self, rule: &RulePlan) -> Result<RuleReadQuery, DynamicError> {
        let required = rule.query.all.iter().map(|component| component.type_id);
        let mut read_fields = BTreeSet::new();
        for condition in &rule.when {
            match condition {
                ConditionPlan::Eq { left, right }
                | ConditionPlan::Lt { left, right }
                | ConditionPlan::Lte { left, right } => {
                    collect_expression(left, &mut read_fields);
                    collect_expression(right, &mut read_fields);
                }
            }
        }
        for action in &rule.actions {
            #[allow(unreachable_patterns)]
            match action {
                ActionPlan::StepTowardI32 {
                    write,
                    target,
                    step,
                } => {
                    read_fields.insert((write.component_id, write.field_id));
                    collect_expression(target, &mut read_fields);
                    collect_expression(step, &mut read_fields);
                }
                _ => {}
            }
        }
        self.read_query(required, read_fields)
    }

    /// 按明确的存在组件与读取字段集合创建过滤查询描述。
    ///
    /// `StableEntityId` 原生身份始终加入读取与存在要求，用于返回每条结果的稳定身份。
    pub fn read_query(
        &self,
        required: impl IntoIterator<Item = StableTypeId>,
        read_fields: impl IntoIterator<Item = (StableTypeId, FieldId)>,
    ) -> Result<RuleReadQuery, DynamicError> {
        let identity_type = self
            .schema
            .components
            .iter()
            .find_map(|(&type_id, binding)| {
                matches!(&binding.storage, StoragePlan::NativeIdentity { .. }).then_some(type_id)
            })
            .unwrap_or(ENGINE_IDENTITY_TYPE_ID);
        let identity_local = self.schema.identity;

        let mut required_set: BTreeSet<StableTypeId> = required.into_iter().collect();
        required_set.insert(identity_type);
        for &type_id in &required_set {
            if type_id != identity_type {
                self.binding(type_id)?;
            }
        }

        let mut grouped: BTreeMap<StableTypeId, Vec<FieldId>> = BTreeMap::new();
        grouped.insert(identity_type, Vec::new());
        for (type_id, field_id) in read_fields {
            let binding = if type_id == identity_type {
                self.schema
                    .components
                    .get(&identity_type)
                    .filter(|binding| {
                        matches!(&binding.storage, StoragePlan::NativeIdentity { .. })
                    })
                    .ok_or(DynamicError::UnknownComponent(type_id))?
            } else {
                self.binding(type_id)?
            };
            if binding.field(field_id).is_none() {
                return Err(DynamicError::UnknownField {
                    type_id,
                    field: field_id,
                });
            }
            let fields = grouped.entry(type_id).or_default();
            if !fields.contains(&field_id) {
                fields.push(field_id);
            }
        }
        for fields in grouped.values_mut() {
            fields.sort();
        }

        let mut read_components = Vec::with_capacity(grouped.len());
        for (type_id, fields) in grouped {
            let (local, kind) = if type_id == identity_type {
                (identity_local, ReadComponentKind::NativeIdentity)
            } else {
                let binding = self.binding(type_id)?;
                let kind = match &binding.storage {
                    StoragePlan::Dynamic(_) => ReadComponentKind::Dynamic,
                    StoragePlan::NativeIdentity { .. } => ReadComponentKind::NativeIdentity,
                    StoragePlan::Native { .. } => ReadComponentKind::Native,
                };
                (binding.local, kind)
            };
            read_components.push(ReadComponentPlan {
                type_id,
                local,
                fields,
                kind,
            });
        }
        let read_set: BTreeSet<StableTypeId> = read_components
            .iter()
            .map(|component| component.type_id)
            .collect();
        let required_components: Vec<StableTypeId> = required_set.into_iter().collect();
        let mut required_only = Vec::new();
        for &type_id in &required_components {
            if !read_set.contains(&type_id) {
                required_only.push(RequiredComponentPlan {
                    local: self.binding(type_id)?.local,
                });
            }
        }

        Ok(RuleReadQuery {
            plan: Arc::new(ReadPlan {
                schema: Arc::clone(&self.schema),
                required_components,
                read_components,
                required_only,
                identity_local,
                identity_type,
            }),
            excluded_markers: Arc::new(Vec::new()),
        })
    }
}

fn collect_expression(expression: &ValueExpr, fields: &mut BTreeSet<(StableTypeId, FieldId)>) {
    if let ValueExpr::Field(address) = expression {
        fields.insert((address.component_id, address.field_id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{
        compile, compile_rules, CompiledSimulation, DeclarationFile, FieldValue, HostAuthorization,
        RuleCapabilities,
    };
    use crate::modding::{preflight_api4, ManifestInput};
    use bevy::ecs::system::RunSystemOnce;

    const ENGINE_MANIFEST: &str = include_str!("../../tests/fixtures/incubator/engine/mod.json");
    const ENGINE_IDENTITY: &str =
        include_str!("../../tests/fixtures/incubator/engine/data/identity.jsonc");
    const LAB_MANIFEST: &str = include_str!("../../tests/fixtures/incubator/lab/mod.json");
    const LAB_COMPONENTS: &str =
        include_str!("../../tests/fixtures/incubator/lab/data/components.jsonc");
    const LAB_PROTOTYPES: &str =
        include_str!("../../tests/fixtures/incubator/lab/data/prototypes.jsonc");
    const LAB_RULES: &str = include_str!("../../tests/fixtures/incubator/lab/rules/heat.jsonc");
    const LAB_VIEWS: &str = include_str!("../../tests/fixtures/incubator/lab/views/thermal.jsonc");
    const IDENTITY: StableTypeId = StableTypeId::new(2);
    const THERMAL: StableTypeId = StableTypeId::new(7001);
    const HEATER: StableTypeId = StableTypeId::new(7002);

    fn fixture() -> CompiledSimulation {
        let preflight = preflight_api4(&[
            ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
            ManifestInput::new("lab/mod.json", LAB_MANIFEST),
        ])
        .expect("API4 预检成功");
        preflight
            .compile_simulation(
                &[
                    DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
                    DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
                    DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
                ],
                &[DeclarationFile::new("lab", "rules/heat.jsonc", LAB_RULES)],
                &[DeclarationFile::new(
                    "lab",
                    "views/thermal.jsonc",
                    LAB_VIEWS,
                )],
                &HostAuthorization::with_stable_entity_id(),
                &RuleCapabilities::with_core_ops(),
            )
            .expect("共享温控夹具装配成功")
    }

    fn run_query(
        world: &mut World,
        query: &RuleReadQuery,
    ) -> Result<Vec<RuleReadRow>, DynamicError> {
        let system = (query.param_builder(),)
            .build_state(world)
            .build_system(|param: RuleReadParam<'_, '_>| param.readings());
        world.run_system_once(system).unwrap()
    }

    fn run_query_bounded(
        world: &mut World,
        query: &RuleReadQuery,
        limit: usize,
    ) -> Result<Vec<RuleReadRow>, DynamicError> {
        let system = (query.param_builder(),)
            .build_state(world)
            .build_system(move |param: RuleReadParam<'_, '_>| param.readings_bounded(limit));
        world.run_system_once(system).unwrap()
    }

    #[test]
    fn real_system_query_filters_presence_and_decodes_only_declared_fields() {
        let simulation = fixture();
        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, simulation.definition()).unwrap();
        let (first, first_id) = binding
            .spawn_from_prototype(&mut world, "lab:incubator")
            .unwrap();
        let (second, second_id) = binding
            .spawn_from_prototype(&mut world, "lab:incubator")
            .unwrap();
        binding
            .write_field(
                &mut world,
                first,
                THERMAL,
                FieldId::new(1),
                FieldValue::I32(123),
            )
            .unwrap();
        binding
            .write_field(
                &mut world,
                second,
                HEATER,
                FieldId::new(2),
                FieldValue::I32(456),
            )
            .unwrap();

        let rule = simulation.rules().rule("lab:heat").unwrap();
        let query = binding.rule_read_query(rule).unwrap();
        assert_eq!(
            query.required_components().collect::<Vec<_>>(),
            vec![IDENTITY, THERMAL, HEATER]
        );
        assert_eq!(
            query.read_components().collect::<Vec<_>>(),
            vec![IDENTITY, THERMAL, HEATER]
        );

        let rows = run_query(&mut world, &query).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].stable_id, first_id);
        assert_eq!(rows[1].stable_id, second_id);
        assert_eq!(
            rows[0].fields.get(&(THERMAL, FieldId::new(1))),
            Some(&DynamicValue::I32(123))
        );
        assert_eq!(
            rows[1].fields.get(&(HEATER, FieldId::new(2))),
            Some(&DynamicValue::I32(456))
        );
        assert_eq!(
            rows[0].fields.get(&(HEATER, FieldId::new(1))).copied(),
            Some(DynamicValue::Bool(true))
        );

        // 只声明存在、不读取字段的组件集合必须与读集合分离。
        let presence_only = binding
            .read_query([THERMAL, HEATER], [(THERMAL, FieldId::new(1))])
            .unwrap();
        assert_eq!(
            presence_only.required_components().collect::<Vec<_>>(),
            vec![IDENTITY, THERMAL, HEATER]
        );
        assert_eq!(
            presence_only.read_components().collect::<Vec<_>>(),
            vec![IDENTITY, THERMAL]
        );
        let rows = run_query(&mut world, &presence_only).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].fields.keys().copied().collect::<Vec<_>>(),
            vec![(THERMAL, FieldId::new(1))]
        );

        // 移除被查询要求的组件后，实体立即从真实 Bevy 查询中消失。
        binding.remove_component(&mut world, first, HEATER).unwrap();
        let rows = run_query(&mut world, &query).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].stable_id, second_id);

        let rows = run_query(&mut world, &presence_only).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].stable_id, second_id);

        // 移除原生身份后，含 StableEntityId 的严格筛选同样排除该实体。
        world.entity_mut(second).remove::<StableEntityId>();
        let rows = run_query(&mut world, &query).unwrap();
        assert!(rows.is_empty());
        let rows = run_query(&mut world, &presence_only).unwrap();
        assert!(rows.is_empty());
    }

    #[test]
    fn closed_query_rejects_build_for_another_world() {
        let simulation = fixture();
        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, simulation.definition()).unwrap();
        binding
            .spawn_from_prototype(&mut world, "lab:incubator")
            .unwrap();
        let query = binding
            .rule_read_query(simulation.rules().rule("lab:heat").unwrap())
            .unwrap();
        assert_eq!(run_query(&mut world, &query).unwrap().len(), 1);

        let mut other = World::new();
        let system = (query.param_builder(),)
            .build_state(&mut other)
            .build_system(|param: RuleReadParam<'_, '_>| param.readings());
        let result: Result<Vec<RuleReadRow>, DynamicError> = other.run_system_once(system).unwrap();
        assert_eq!(result, Err(DynamicError::CrossWorld));

        let system = (query.param_builder(),)
            .build_state(&mut world)
            .build_system(|param: RuleReadParam<'_, '_>| param.readings());
        world.remove_resource::<ActiveBinding>();
        let result: Result<Vec<RuleReadRow>, DynamicError> = world.run_system_once(system).unwrap();
        assert_eq!(result, Err(DynamicError::StaleBinding));

        let mut foreign_world = World::new();
        let _ = DynamicWorld::bind(&mut foreign_world, simulation.definition()).unwrap();
        let foreign = foreign_world
            .remove_resource::<ActiveBinding>()
            .expect("foreign ActiveBinding 应存在");
        world.insert_resource(foreign);
        let system = (query.param_builder(),)
            .build_state(&mut world)
            .build_system(|param: RuleReadParam<'_, '_>| param.readings());
        let result: Result<Vec<RuleReadRow>, DynamicError> = world.run_system_once(system).unwrap();
        assert_eq!(result, Err(DynamicError::StaleBinding));
    }

    #[test]
    fn dynamic_rule_without_declared_identity_gets_only_internal_stable_id() {
        let preflight = preflight_api4(&[ManifestInput::new("lab/mod.json", LAB_MANIFEST)])
            .expect("lab 清单预检成功");
        let prototypes = LAB_PROTOTYPES.replace("\"engine:identity\": {},", "");
        let definition = compile(
            &[
                DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
                DeclarationFile::new("lab", "data/prototypes.jsonc", &prototypes),
            ],
            &HostAuthorization::new(),
        )
        .expect("无 identity 的动态定义必须编译成功");
        let rules = compile_rules(
            &preflight,
            &definition,
            &[DeclarationFile::new("lab", "rules/heat.jsonc", LAB_RULES)],
            &RuleCapabilities::with_core_ops(),
        )
        .expect("无 identity 的动态规则必须编译成功");
        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, &definition).unwrap();
        let (_, stable_id) = binding
            .spawn_from_prototype(&mut world, "lab:incubator")
            .unwrap();
        let query = binding
            .rule_read_query(rules.rule("lab:heat").unwrap())
            .unwrap();
        assert_eq!(
            query.required_components().collect::<Vec<_>>(),
            vec![IDENTITY, THERMAL, HEATER]
        );
        assert_eq!(
            query.read_components().collect::<Vec<_>>(),
            vec![IDENTITY, THERMAL, HEATER]
        );
        assert!(query.read_fields().all(|(type_id, _)| type_id != IDENTITY));
        assert_eq!(
            binding
                .read_query([THERMAL], [(IDENTITY, FieldId::new(1))])
                .map(|_| ()),
            Err(DynamicError::UnknownComponent(IDENTITY)),
            "未声明 engine:identity 时不能读取其字段"
        );
        let rows = run_query(&mut world, &query).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].stable_id, stable_id);
        assert!(rows[0]
            .fields
            .keys()
            .all(|(type_id, _)| *type_id != IDENTITY));
    }

    #[test]
    fn readings_bounded_and_identity_dedup_checks() {
        let simulation = fixture();
        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, simulation.definition()).unwrap();
        let (first, first_id) = binding
            .spawn_from_prototype(&mut world, "lab:incubator")
            .unwrap();
        let (second, _) = binding
            .spawn_from_prototype(&mut world, "lab:incubator")
            .unwrap();
        let query = binding
            .rule_read_query(simulation.rules().rule("lab:heat").unwrap())
            .unwrap();

        assert_eq!(
            run_query_bounded(&mut world, &query, 0),
            Err(DynamicError::QueryBudgetExceeded { limit: 0 })
        );
        assert_eq!(
            run_query_bounded(&mut world, &query, 1),
            Err(DynamicError::QueryBudgetExceeded { limit: 1 })
        );
        assert_eq!(run_query_bounded(&mut world, &query, 2).unwrap().len(), 2);
        assert!(run_query_bounded(&mut world, &query, 3).is_ok());

        world.entity_mut(second).insert(first_id);
        assert_eq!(
            run_query(&mut world, &query),
            Err(DynamicError::DuplicateStableEntityId(first_id))
        );
        world.entity_mut(second).insert(StableEntityId(0));
        assert_eq!(
            run_query(&mut world, &query),
            Err(DynamicError::InvalidStableEntityId)
        );
        let _ = first;
    }
}
