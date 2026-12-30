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
    ActionPlan, ConditionPlan, FieldId, FieldValue as DefinitionFieldValue, NativeHostRegistry,
    RulePlan, StableTypeId, ValueExpr, ENGINE_IDENTITY_TYPE_ID,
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

type DirectReadQueryData = (
    Entity,
    &'static StableEntityId,
    super::columns::DynamicColumns,
);

struct ReadPlan {
    schema: Arc<Schema>,
    required_components: Vec<StableTypeId>,
    read_components: Vec<ReadComponentPlan>,
    required_only: Vec<RequiredComponentPlan>,
    identity_local: LocalComponent,
    identity_type: StableTypeId,
    dense: Option<DensePlan>,
}

/// 在构造规则查询时固定列号、字段类型、偏移和输出位置。只保存布局，不保存 ECS 借用。
#[derive(Default)]
struct DensePlan {
    columns: Vec<(LocalComponent, StableTypeId)>,
    integers: Vec<DenseField>,
    booleans: Vec<DenseField>,
}

struct DenseField {
    column: usize,
    offset: usize,
    slot: usize,
}

impl DensePlan {
    fn bind(schema: &Schema, components: &[ReadComponentPlan]) -> Option<Self> {
        let mut plan = Self::default();
        let mut slot = 0;
        for component in components.iter().filter(|c| !c.fields.is_empty()) {
            let StoragePlan::Dynamic(layout) = &schema.components.get(&component.type_id)?.storage
            else {
                return None;
            };
            let column = plan.columns.len();
            plan.columns.push((component.local, component.type_id));
            for id in &component.fields {
                let (fields, offset) = match layout.fields.get(id)?.encoding {
                    layout::FieldEncoding::I32 { offset } => (&mut plan.integers, offset),
                    layout::FieldEncoding::Bool { offset } => (&mut plan.booleans, offset),
                    _ => return None,
                };
                fields.push(DenseField {
                    column,
                    offset,
                    slot,
                });
                slot += 1;
            }
        }
        Some(plan)
    }
}

struct FieldReader<'a> {
    bytes: &'a [u8],
    stride: usize,
    slot: usize,
}

impl DenseField {
    fn reader<'a>(&self, columns: &[(&'a [u8], usize)]) -> Result<FieldReader<'a>, DynamicError> {
        let (bytes, stride) = columns[self.column];
        let bytes = bytes
            .get(self.offset..)
            .ok_or(DynamicError::AdapterRejected)?;
        Ok(FieldReader {
            bytes,
            stride,
            slot: self.slot,
        })
    }
}

struct DenseRows<'a> {
    entities: &'a [Entity],
    ids: &'a [StableEntityId],
    index: &'a mut usize,
    previous: &'a mut u64,
    limit: usize,
}

impl DenseRows<'_> {
    // 常见字段数量按表分派。定长数组让编译器看见输出宽度，行内无组件查找或编码分派。
    #[inline]
    fn visit(
        self,
        integers: &[FieldReader<'_>],
        booleans: &[FieldReader<'_>],
        values: &mut [DynamicValue],
        visit: &mut impl FnMut(StableEntityId, Entity, &[DynamicValue]),
    ) -> Result<bool, DynamicError> {
        for (row, (&entity, &id)) in self.entities.iter().zip(self.ids).enumerate() {
            if *self.index >= self.limit {
                return Err(DynamicError::QueryBudgetExceeded { limit: self.limit });
            }
            if id.0 <= *self.previous {
                return Ok(false);
            }
            *self.previous = id.0;
            for field in integers {
                let raw = field
                    .bytes
                    .get(row * field.stride..)
                    .and_then(|tail| tail.first_chunk::<4>())
                    .ok_or(DynamicError::AdapterRejected)?;
                values[field.slot] = DynamicValue::I32(i32::from_le_bytes(*raw));
            }
            for field in booleans {
                let byte = *field
                    .bytes
                    .get(row * field.stride)
                    .ok_or(DynamicError::AdapterRejected)?;
                if byte > 1 {
                    return Err(DynamicError::InvalidDefinition(
                        "动态 bool 字节不是 0/1".into(),
                    ));
                }
                values[field.slot] = DynamicValue::Bool(byte == 1);
            }
            visit(id, entity, values);
            *self.index += 1;
        }
        Ok(true)
    }
}

impl ReadPlan {
    fn markers(
        &self,
        world: &World,
        frozen: &[ComponentId],
    ) -> Result<Vec<ComponentId>, DynamicError> {
        if world.id() != self.schema.world_id {
            return Err(DynamicError::CrossWorld);
        }
        let mut markers = frozen.to_vec();
        for marker in QueryExclusionMarkers::resolve(world)? {
            if !markers.contains(&marker) {
                markers.push(marker);
            }
        }
        Ok(markers)
    }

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

    fn configure_direct(
        &self,
        builder: &mut QueryBuilder<'_, DirectReadQueryData>,
        excluded_markers: &[ComponentId],
    ) {
        for component in &self.read_components {
            builder.ref_id(component.local.query_component_id());
        }
        for component in &self.required_only {
            builder.with_id(component.local.query_component_id());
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
        type ConfigureQuery =
            Box<dyn FnOnce(&mut QueryBuilder<FilteredEntityRef<'static, 'static>>)>;
        let query: QueryParamBuilder<ConfigureQuery> = QueryParamBuilder::new_box(move |builder| {
            let Ok(markers) = configure_plan.markers(builder.world(), &excluded_markers) else {
                configure_valid.store(false, Ordering::Relaxed);
                return;
            };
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

    /// 生成预编译 direct 系统专用查询参数构造器。
    ///
    /// 与 [`Self::param_builder`] 使用相同的 `WorldId` 核对、冻结排除标记与组件读访问集合；
    /// 连续列读取不可用时由内部通用读取参数承担回退。
    pub(crate) fn direct_param_builder(
        &self,
    ) -> impl SystemParamBuilder<DirectReadParam<'static, 'static>> + 'static {
        let configure_plan = self.plan.clone();
        let excluded_markers = Arc::clone(&self.excluded_markers);
        type ConfigureQuery = Box<dyn FnOnce(&mut QueryBuilder<DirectReadQueryData>)>;
        let direct: QueryParamBuilder<ConfigureQuery> =
            QueryParamBuilder::new_box(move |builder| {
                let Ok(markers) = configure_plan.markers(builder.world(), &excluded_markers) else {
                    return;
                };
                configure_plan.configure_direct(builder, &markers);
            });
        DirectReadParamBuilder {
            fallback: self.param_builder(),
            direct,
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

/// 预编译 direct 系统专用查询参数：连续列读取不可用时回退到通用规则读取。
#[derive(SystemParam)]
#[system_param(builder)]
pub(crate) struct DirectReadParam<'w, 's> {
    fallback: RuleReadParam<'w, 's>,
    direct: Query<'w, 's, DirectReadQueryData>,
}

/// 单条匹配实体的已解码读取结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleReadRow {
    pub entity: Entity,
    pub stable_id: StableEntityId,
    pub fields: BTreeMap<(StableTypeId, FieldId), DynamicValue>,
}

/// 运行时批量读取结果：`values` 按 `keys` 顺序连续存放各主体槽位。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RuleReadBatch {
    pub(crate) subjects: Vec<(StableEntityId, Entity, usize)>,
    pub(crate) keys: Vec<(StableTypeId, FieldId)>,
    pub(crate) values: Vec<DynamicValue>,
}

enum PreparedKind<'a> {
    Identity {
        field_count: usize,
    },
    Native {
        registry: Option<&'a NativeHostRegistry>,
        type_id: StableTypeId,
        fields: &'a [FieldId],
    },
    Dynamic {
        local: LocalComponent,
        type_id: StableTypeId,
        fields: Vec<(&'a layout::FieldPlan, FieldId)>,
    },
}

struct PreparedRead<'a> {
    components: Vec<PreparedKind<'a>>,
}

impl<'a> PreparedRead<'a> {
    fn prepare(plan: &'a ReadPlan) -> Result<Self, DynamicError> {
        let mut components = Vec::with_capacity(plan.read_components.len());
        for component in &plan.read_components {
            let kind = match component.kind {
                ReadComponentKind::NativeIdentity => PreparedKind::Identity {
                    field_count: component.fields.len(),
                },
                ReadComponentKind::Native => PreparedKind::Native {
                    registry: plan.schema.native_registry(),
                    type_id: component.type_id,
                    fields: &component.fields,
                },
                ReadComponentKind::Dynamic => {
                    let binding = plan
                        .schema
                        .components
                        .get(&component.type_id)
                        .ok_or(DynamicError::UnknownComponent(component.type_id))?;
                    let StoragePlan::Dynamic(layout_plan) = &binding.storage else {
                        return Err(DynamicError::InvalidDefinition(format!(
                            "组件 {} 不是动态布局",
                            component.type_id
                        )));
                    };
                    let mut fields = Vec::with_capacity(component.fields.len());
                    for &field_id in &component.fields {
                        let field = layout_plan.fields.get(&field_id).ok_or(
                            DynamicError::UnknownField {
                                type_id: component.type_id,
                                field: field_id,
                            },
                        )?;
                        fields.push((field, field_id));
                    }
                    PreparedKind::Dynamic {
                        local: component.local,
                        type_id: component.type_id,
                        fields,
                    }
                }
            };
            components.push(kind);
        }
        Ok(Self { components })
    }

    fn decode_into(
        &self,
        world_id: WorldId,
        entity_ref: &FilteredEntityRef<'_, '_>,
        stable_id: StableEntityId,
        values: &mut Vec<DynamicValue>,
    ) -> Result<(), DynamicError> {
        for component in &self.components {
            match component {
                PreparedKind::Identity { field_count } => {
                    for _ in 0..*field_count {
                        values.push(DynamicValue::StableEntityId(stable_id));
                    }
                }
                PreparedKind::Native {
                    registry,
                    type_id,
                    fields,
                } => {
                    let registry =
                        registry.ok_or(DynamicError::MissingNativeBinding { type_id: *type_id })?;
                    for &field_id in *fields {
                        let value = registry
                            .read_filtered(*type_id, *entity_ref, field_id)
                            .ok_or(DynamicError::NativeReadFailed {
                                type_id: *type_id,
                                field: field_id,
                            })?;
                        values.push(match value {
                            DefinitionFieldValue::I32(value) => DynamicValue::I32(value),
                            DefinitionFieldValue::Bool(value) => DynamicValue::Bool(value),
                        });
                    }
                }
                PreparedKind::Dynamic {
                    local,
                    type_id,
                    fields,
                } => {
                    local
                        .filtered_bytes(world_id, entity_ref, |bytes| {
                            for &(field, field_id) in fields {
                                let value = layout::decode_field(field, *type_id, field_id, bytes)?;
                                values.push(value);
                            }
                            Ok::<_, DynamicError>(())
                        })
                        .ok_or(DynamicError::MissingComponent { type_id: *type_id })??;
                }
            }
        }
        Ok(())
    }
}

fn read_keys(plan: &ReadPlan) -> Vec<(StableTypeId, FieldId)> {
    let capacity = plan
        .read_components
        .iter()
        .map(|component| component.fields.len())
        .sum();
    let mut keys = Vec::with_capacity(capacity);
    for component in &plan.read_components {
        for &field_id in &component.fields {
            keys.push((component.type_id, field_id));
        }
    }
    keys
}

impl RuleReadParam<'_, '_> {
    /// Bevy 的无逐实体过滤 Query 可从匹配表长度计数，不读取字段。
    pub(crate) fn matched_len(&self) -> Result<usize, DynamicError> {
        self.checked_plan()?;
        Ok(self.query.iter().len())
    }

    /// 直接系统复用单行暂存区。顺序创建的主体只遍历一次；遇到表迁移导致的
    /// 乱序时，调用方丢弃私有输出并用规范批次重新求值。
    pub(crate) fn visit_ordered(
        &self,
        limit: usize,
        mut visit: impl FnMut(StableEntityId, Entity, &[DynamicValue]),
    ) -> Result<bool, DynamicError> {
        let plan = self.checked_plan()?;
        let prepared = PreparedRead::prepare(plan)?;
        let mut values = Vec::new();
        let mut previous = 0;
        for (index, entity) in self.query.iter().enumerate() {
            if index >= limit {
                return Err(DynamicError::QueryBudgetExceeded { limit });
            }
            let id = plan
                .identity_local
                .filtered_identity(self.world_id, &entity)
                .ok_or(DynamicError::MissingComponent {
                    type_id: plan.identity_type,
                })?;
            if id.0 <= previous {
                return Ok(false);
            }
            previous = id.0;
            values.clear();
            prepared.decode_into(self.world_id, &entity, id, &mut values)?;
            visit(id, entity.id(), &values);
        }
        Ok(true)
    }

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
        let mut prepared: Option<PreparedRead<'_>> = None;
        let mut keys = Vec::new();
        let mut scratch = Vec::new();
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
            if prepared.is_none() {
                keys = read_keys(plan);
                prepared = Some(PreparedRead::prepare(plan)?);
            }
            let prepared = prepared.as_ref().expect("prepared 已初始化");
            scratch.clear();
            prepared.decode_into(world_id, &entity_ref, stable_id, &mut scratch)?;
            let mut fields = BTreeMap::new();
            for (key, value) in keys.iter().zip(&scratch) {
                fields.insert(*key, *value);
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

    /// 运行时批量读取：单次扫描按预定槽写入连续 `values`，按 `StableEntityId` 排序后
    /// 检查零值/重复身份；跨 World、排除标记与预算语义与 [`Self::readings_bounded`] 一致。
    pub(crate) fn read_batch_bounded(&self, limit: usize) -> Result<RuleReadBatch, DynamicError> {
        let plan = self.checked_plan()?;
        let world_id = self.world_id;
        let keys = read_keys(plan);
        let block = keys.len();
        let count = self.query.iter().len().min(limit);
        let mut subjects = Vec::with_capacity(count);
        let mut values = Vec::with_capacity(count.saturating_mul(block));
        let mut prepared: Option<PreparedRead<'_>> = None;
        for entity_ref in &self.query {
            if subjects.len() >= limit {
                return Err(DynamicError::QueryBudgetExceeded { limit });
            }
            if prepared.is_none() {
                prepared = Some(PreparedRead::prepare(plan)?);
            }
            let prepared = prepared.as_ref().expect("prepared 已初始化");
            let stable_id = plan
                .identity_local
                .filtered_identity(world_id, &entity_ref)
                .ok_or(DynamicError::MissingComponent {
                    type_id: plan.identity_type,
                })?;
            let offset = values.len();
            prepared.decode_into(world_id, &entity_ref, stable_id, &mut values)?;
            debug_assert_eq!(values.len() - offset, block);
            subjects.push((stable_id, entity_ref.id(), offset));
        }
        let mut batch = RuleReadBatch {
            subjects,
            keys,
            values,
        };
        batch
            .subjects
            .sort_by_key(|&(stable_id, entity, _)| (stable_id.0, entity));
        let mut previous = None;
        for &(stable_id, _, _) in &batch.subjects {
            if stable_id.0 == 0 {
                return Err(DynamicError::InvalidStableEntityId);
            }
            if previous == Some(stable_id) {
                return Err(DynamicError::DuplicateStableEntityId(stable_id));
            }
            previous = Some(stable_id);
        }
        // 主体记录携带原始偏移，表顺序变化时无需再复制整个字段缓冲区。
        Ok(batch)
    }
}

impl DirectReadParam<'_, '_> {
    /// 仅在整个查询恰好覆盖一张非空密集表时借出列。槽位顺序与标量路径一致。
    pub(crate) fn single_table<R>(
        &self,
        count: usize,
        visit: impl FnOnce(
            &[Entity],
            &[StableEntityId],
            &[crate::dynamic::ColumnField<'_>],
            &[&[u8]],
        ) -> Option<R>,
    ) -> Option<R> {
        let dense = self.fallback.checked_plan().ok()?.dense.as_ref()?;
        let mut chunks = self
            .direct
            .contiguous_iter()
            .ok()?
            .filter(|(e, _, _)| !e.is_empty());
        let (entities, ids, chunk) = chunks.next()?;
        if entities.len() != count || ids.len() != count || chunks.next().is_some() {
            return None;
        }
        let columns = dense
            .columns
            .iter()
            .map(|&(local, _)| chunk.column(local).map(|(bytes, _)| bytes))
            .collect::<Option<Vec<_>>>()?;
        let mut fields = vec![
            crate::dynamic::ColumnField {
                bytes: &[],
                stride: 0,
                boolean: false
            };
            dense.integers.len() + dense.booleans.len()
        ];
        for (boolean, group) in [(false, &dense.integers), (true, &dense.booleans)] {
            for field in group {
                let (bytes, stride) = chunk.column(dense.columns[field.column].0)?;
                if stride.checked_mul(count)? != bytes.len()
                    || field.offset.checked_add(if boolean { 1 } else { 4 })? > stride
                {
                    return None;
                }
                fields[field.slot] = crate::dynamic::ColumnField {
                    bytes: bytes.get(field.offset..)?,
                    stride,
                    boolean,
                };
            }
        }
        visit(entities, ids, &fields, &columns)
    }

    /// 直接系统顺序遍历：纯动态且密集查询按表一次取得列并逐行解码，
    /// 其余情况回退到通用读取语义。
    pub(crate) fn visit_ordered(
        &self,
        limit: usize,
        mut visit: impl FnMut(StableEntityId, Entity, &[DynamicValue]),
    ) -> Result<bool, DynamicError> {
        let plan = self.fallback.checked_plan()?;
        let Some(dense) = &plan.dense else {
            return self.fallback.visit_ordered(limit, visit);
        };
        let Ok(chunks) = self.direct.contiguous_iter() else {
            return self.fallback.visit_ordered(limit, visit);
        };
        let mut columns = Vec::with_capacity(dense.columns.len());
        let mut integers = Vec::with_capacity(dense.integers.len());
        let mut booleans = Vec::with_capacity(dense.booleans.len());
        let width = dense.integers.len() + dense.booleans.len();
        let mut values = Vec::new();
        let mut index = 0usize;
        let mut previous = 0;
        for (entities, ids, chunk) in chunks {
            if entities.is_empty() {
                continue;
            }
            if entities.len() != ids.len() {
                return Err(DynamicError::MissingComponent {
                    type_id: plan.identity_type,
                });
            }
            columns.clear();
            for &(local, type_id) in &dense.columns {
                let (bytes, stride) = chunk
                    .column(local)
                    .ok_or(DynamicError::MissingComponent { type_id })?;
                if stride.checked_mul(entities.len()) != Some(bytes.len()) {
                    return Err(DynamicError::AdapterRejected);
                }
                columns.push((bytes, stride));
            }
            integers.clear();
            booleans.clear();
            for field in &dense.integers {
                integers.push(field.reader(&columns)?);
            }
            for field in &dense.booleans {
                booleans.push(field.reader(&columns)?);
            }
            let rows = DenseRows {
                entities,
                ids,
                index: &mut index,
                previous: &mut previous,
                limit,
            };
            let ordered = match width {
                1 => rows.visit(
                    &integers,
                    &booleans,
                    &mut [DynamicValue::I32(0); 1],
                    &mut visit,
                ),
                2 => rows.visit(
                    &integers,
                    &booleans,
                    &mut [DynamicValue::I32(0); 2],
                    &mut visit,
                ),
                3 => rows.visit(
                    &integers,
                    &booleans,
                    &mut [DynamicValue::I32(0); 3],
                    &mut visit,
                ),
                4 => rows.visit(
                    &integers,
                    &booleans,
                    &mut [DynamicValue::I32(0); 4],
                    &mut visit,
                ),
                _ => {
                    values.resize(width, DynamicValue::I32(0));
                    rows.visit(&integers, &booleans, &mut values, &mut visit)
                }
            }?;
            if !ordered {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// 乱序或表迁移时回退到通用批量读取，保持原有排序与身份校验语义。
    pub(crate) fn read_batch_bounded(&self, limit: usize) -> Result<RuleReadBatch, DynamicError> {
        self.fallback.read_batch_bounded(limit)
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
            if let ActionPlan::StepTowardI32 {
                write,
                target,
                step,
            } = action
            {
                read_fields.insert((write.component_id, write.field_id));
                collect_expression(target, &mut read_fields);
                collect_expression(step, &mut read_fields);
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
                dense: DensePlan::bind(&self.schema, &read_components),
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

    fn run_batch_bounded(
        world: &mut World,
        query: &RuleReadQuery,
        limit: usize,
    ) -> Result<RuleReadBatch, DynamicError> {
        let system = (query.param_builder(),)
            .build_state(world)
            .build_system(move |param: RuleReadParam<'_, '_>| param.read_batch_bounded(limit));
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

    #[test]
    fn read_batch_matches_readings_and_preserves_budget_and_identity_checks() {
        let simulation = fixture();
        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, simulation.definition()).unwrap();
        let (first, first_id) = binding
            .spawn_from_prototype(&mut world, "lab:incubator")
            .unwrap();
        let (second, second_id) = binding
            .spawn_from_prototype(&mut world, "lab:incubator")
            .unwrap();
        let (third, third_id) = binding
            .spawn_from_prototype(&mut world, "lab:incubator")
            .unwrap();
        for (entity, value) in [(first, 11), (second, 22), (third, 33)] {
            binding
                .write_field(
                    &mut world,
                    entity,
                    THERMAL,
                    FieldId::new(1),
                    FieldValue::I32(value),
                )
                .unwrap();
        }
        let query = binding
            .rule_read_query(simulation.rules().rule("lab:heat").unwrap())
            .unwrap();
        world.entity_mut(first).insert(second_id);
        world.entity_mut(second).insert(first_id);
        let rows = run_query(&mut world, &query).unwrap();
        let batch = run_batch_bounded(&mut world, &query, 10).unwrap();
        assert_eq!(batch.subjects.len(), rows.len());
        assert_eq!(
            batch.keys,
            rows[0].fields.keys().copied().collect::<Vec<_>>()
        );
        for (index, row) in rows.iter().enumerate() {
            let (stable_id, entity, offset) = batch.subjects[index];
            assert_eq!(stable_id, row.stable_id);
            assert_eq!(entity, row.entity);
            assert_eq!(offset % batch.keys.len(), 0);
            let values = &batch.values[offset..offset + batch.keys.len()];
            assert_eq!(row.fields.len(), values.len());
            for (key, value) in batch.keys.iter().zip(values) {
                assert_eq!(row.fields.get(key), Some(value));
            }
        }
        let mut expected_ids = vec![first_id, second_id, third_id];
        expected_ids.sort_by_key(|id| id.0);
        assert_eq!(
            batch
                .subjects
                .iter()
                .map(|subject| subject.0)
                .collect::<Vec<_>>(),
            expected_ids
        );

        assert_eq!(
            run_batch_bounded(&mut world, &query, 0).unwrap_err(),
            DynamicError::QueryBudgetExceeded { limit: 0 }
        );
        assert_eq!(
            run_batch_bounded(&mut world, &query, 2).unwrap_err(),
            DynamicError::QueryBudgetExceeded { limit: 2 }
        );
        assert_eq!(
            run_batch_bounded(&mut world, &query, 3)
                .unwrap()
                .subjects
                .len(),
            3
        );

        world.entity_mut(third).insert(first_id);
        assert_eq!(
            run_batch_bounded(&mut world, &query, usize::MAX).unwrap_err(),
            DynamicError::DuplicateStableEntityId(first_id)
        );
        world.entity_mut(third).insert(StableEntityId(0));
        assert_eq!(
            run_batch_bounded(&mut world, &query, usize::MAX).unwrap_err(),
            DynamicError::InvalidStableEntityId
        );
    }
}
