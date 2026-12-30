//! 动态组件的一对一 Bevy 注册与按 `World` 绑定（RFC §6.2 / §13 PR4）。
//!
//! `FrozenDefinition` 先被规划成与 `World` 无关的布局，再在目标 `World` 中通过
//! Bevy 描述符注册。返回的 [`DynamicWorld`] 只记录不透明布局与所属 `WorldId`，
//! 不暴露 `ComponentId`，也不接受外界传入的 `ComponentId`。每个 `World` 内的
//! 注册幂等，并拒绝切换到不同的活跃定义。
//!
//! 动态字段布局为对齐 1 的固定纯字节（`i32` 小端、`bool` 0/1），默认按 `FieldId`
//! 升序排列；可在 `World` 首次绑定前显式启用 [`DynamicLayoutMode::AlignedCompact`]
//! 按字段对齐重排为紧凑布局，绑定后禁止热切换。原生组件与 `engine:identity` 绑定
//! 不受布局模式影响。原始内存操作只存在于私有 `adapter` 模块。

mod adapter;
mod layout;
mod persist;
#[cfg(test)]
mod tests;

pub(crate) use adapter::{entity_words, DirectReadParam, RuleReadBatch};
#[derive(Clone, Copy)]
pub(crate) struct ColumnField<'a> {
    pub(crate) bytes: &'a [u8],
    pub(crate) stride: usize,
    pub(crate) boolean: bool,
}
pub use adapter::{RuleReadParam, RuleReadQuery, RuleReadRow};
pub use persist::PersistError;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use bevy::ecs::entity::Entity;
use bevy::ecs::resource::Resource;
use bevy::ecs::world::{World, WorldId};

use crate::definition::{
    Access, CompiledSimulation, FieldId, FieldValue, FrozenDefinition, NativeFieldType,
    NativeHostRegistry, NativeWorldBindings, StableTypeId, STABLE_ENTITY_ID_BINDING,
};
use crate::identity::{StableEntityId, StableIdAllocator};

use adapter::LocalComponent;
use layout::{ComponentPlan, StoragePlan};

/// 动态字段物理布局模式。
///
/// 仅影响动态组件的字段偏移与物理描述符名；不改变冻结定义、稳定字段集合、默认值、
/// 逻辑快照、稳定身份或原生组件绑定。模式在 `World` 首次绑定时固定，之后禁止切换。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DynamicLayoutMode {
    /// 默认参考布局：字段按 `FieldId` 升序紧排，对齐 1。
    #[default]
    FieldIdOrder,
    /// 紧凑对齐布局：字段按类型对齐降序、同对齐按 `FieldId` 升序紧排，仍为对齐 1。
    AlignedCompact,
}

/// 动态字段或原生身份字段的读取结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DynamicValue {
    /// `i32` 字段。
    I32(i32),
    /// `bool` 字段。
    Bool(bool),
    /// 原生只读身份字段。
    StableEntityId(StableEntityId),
}

/// 动态组件绑定与操作错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DynamicError {
    /// 该绑定不属于传入的 `World`。
    CrossWorld,
    /// 所属 `World` 的活跃绑定已丢失或不是创建此凭据的那一份。
    StaleBinding,
    /// 同一个 `World` 已有不同的活跃定义。
    DefinitionMismatch,
    /// 同一个 `World` 已绑定其他布局模式，或绑定后试图热切换布局。
    LayoutModeMismatch,
    /// 冻结定义包含首版不支持或非法的形态。
    InvalidDefinition(String),
    /// 定义内没有该稳定类型 ID。
    UnknownComponent(StableTypeId),
    /// 组件没有该字段 ID。
    UnknownField {
        type_id: StableTypeId,
        field: FieldId,
    },
    /// 原型按字段名引用了不存在的字段。
    UnknownFieldName { component: String, field: String },
    /// 实体不在该 `World` 中。
    MissingEntity,
    /// 实体缺少该动态组件。
    MissingComponent { type_id: StableTypeId },
    /// 组件或字段只读，或原生身份不能按普通组件增删改。
    ReadOnly {
        type_id: StableTypeId,
        field: Option<FieldId>,
    },
    /// 写入值与字段类型不匹配。
    WrongType {
        type_id: StableTypeId,
        field: FieldId,
    },
    /// `i32` 值超出冻结的 min/max 范围。
    OutOfRange {
        type_id: StableTypeId,
        field: FieldId,
        value: i32,
        min: Option<i32>,
        max: Option<i32>,
    },
    /// 宿主指定的稳定身份为 0（保留给 M3 私有恢复路径）。
    InvalidStableEntityId,
    /// 该稳定身份已被同一 `World` 中另一个实体占用（保留给 M3 私有恢复路径）。
    DuplicateStableEntityId(StableEntityId),
    /// 稳定身份发号器无法继续单调递增（拒绝 `u64::MAX`）。
    StableEntityIdExhausted,
    /// 查询结果数量超过调用方给定预算。
    QueryBudgetExceeded { limit: usize },
    /// 定义声明了宿主未注册的原生绑定/构造器。
    MissingNativeBinding { type_id: StableTypeId },
    /// 原生绑定与当前 World 的注册模式或组件 ID 不一致。
    NativeBindingMismatch { type_id: StableTypeId },
    /// 原生 getter 拒绝/返回失败。
    NativeReadFailed {
        type_id: StableTypeId,
        field: FieldId,
    },
    /// 原型选中了缺少构造器的原生组件。
    NativeConstructUnavailable { type_id: StableTypeId },
    /// 定义中没有该原型。
    UnknownPrototype(String),
    /// 内部适配层拒绝未满足其前置条件的操作。
    AdapterRejected,
}

impl fmt::Display for DynamicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CrossWorld => write!(f, "动态绑定不属于当前 World"),
            Self::StaleBinding => write!(f, "当前 World 的活跃动态绑定已失效"),
            Self::DefinitionMismatch => write!(f, "World 已绑定不同的活跃定义"),
            Self::LayoutModeMismatch => write!(f, "World 已绑定动态布局，禁止切换布局模式"),
            Self::InvalidDefinition(message) => write!(f, "动态定义非法：{message}"),
            Self::UnknownComponent(type_id) => write!(f, "未知动态组件类型 {type_id}"),
            Self::UnknownField { type_id, field } => {
                write!(f, "组件 {type_id} 不存在字段 {field}")
            }
            Self::UnknownFieldName { component, field } => {
                write!(f, "组件 {component} 不存在字段 {field}")
            }
            Self::MissingEntity => write!(f, "实体不在当前 World 中"),
            Self::MissingComponent { type_id } => write!(f, "实体缺少组件 {type_id}"),
            Self::ReadOnly { type_id, field } => match field {
                Some(field) => write!(f, "组件 {type_id} 的字段 {field} 只读"),
                None => write!(f, "组件 {type_id} 只读，不能增删改"),
            },
            Self::WrongType { type_id, field } => {
                write!(f, "组件 {type_id} 字段 {field} 类型不匹配")
            }
            Self::OutOfRange {
                type_id,
                field,
                value,
                min,
                max,
            } => write!(
                f,
                "组件 {type_id} 字段 {field} 的值 {value} 超出范围 [{min:?}, {max:?}]"
            ),
            Self::InvalidStableEntityId => write!(f, "稳定实体身份不能为 0"),
            Self::DuplicateStableEntityId(id) => {
                write!(f, "稳定实体身份 {} 已被占用", id.0)
            }
            Self::StableEntityIdExhausted => {
                write!(f, "稳定实体身份发号器已耗尽，拒绝 u64::MAX")
            }
            Self::QueryBudgetExceeded { limit } => {
                write!(f, "查询结果数量超过预算上限 {limit}")
            }
            Self::MissingNativeBinding { type_id } => {
                write!(f, "原生组件 {type_id} 缺少宿主注册/构造器")
            }
            Self::NativeBindingMismatch { type_id } => {
                write!(f, "原生组件 {type_id} 的宿主绑定不一致")
            }
            Self::NativeReadFailed { type_id, field } => {
                write!(f, "原生组件 {type_id} 字段 {field} getter 读取失败")
            }
            Self::NativeConstructUnavailable { type_id } => {
                write!(f, "原型选中的原生组件 {type_id} 缺少构造器")
            }
            Self::UnknownPrototype(id) => write!(f, "未知原型 {id}"),
            Self::AdapterRejected => write!(f, "动态组件适配层拒绝操作"),
        }
    }
}

impl std::error::Error for DynamicError {}

struct ComponentBinding {
    access: Access,
    storage: StoragePlan,
    local: LocalComponent,
}

impl ComponentBinding {
    fn field(&self, field: FieldId) -> Option<&layout::FieldPlan> {
        self.storage.fields().get(&field)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NativeFieldSignature {
    name: String,
    id: FieldId,
    field_type: NativeFieldType,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NativeSpecSignature {
    binding: String,
    component_id: String,
    type_id: StableTypeId,
    schema_version: u32,
    fields: Vec<NativeFieldSignature>,
}

#[derive(Clone)]
struct NativeRuntime {
    registry: NativeHostRegistry,
    bindings: NativeWorldBindings,
    signature: Vec<NativeSpecSignature>,
}

struct Schema {
    world_id: WorldId,
    definition: FrozenDefinition,
    layout_mode: DynamicLayoutMode,
    components: BTreeMap<StableTypeId, ComponentBinding>,
    identity: LocalComponent,
    native: Option<NativeRuntime>,
}

impl Schema {
    fn native_registry(&self) -> Option<&NativeHostRegistry> {
        self.native.as_ref().map(|native| &native.registry)
    }
}

#[derive(Resource)]
struct ActiveBinding {
    schema: Arc<Schema>,
}

/// `World` 私有的布局模式选择；仅在首次绑定前由显式入口写入。
#[derive(Resource, Default)]
struct LayoutModeSelection {
    mode: DynamicLayoutMode,
}

/// 绑定到单个 `World` 的动态组件访问凭据。
///
/// 所有字段私有；只能在 [`DynamicWorld::bind`] 成功时取得。凭据同时核对 `Schema`
/// 记录的原始 Bevy `WorldId` 与 `World` 内的私有活跃绑定，不能伪造，也不能拿到
/// 别的 `World` 使用。
#[derive(Clone)]
pub struct DynamicWorld {
    schema: Arc<Schema>,
}

struct PlannedComponent {
    type_id: StableTypeId,
    plan: ComponentPlan,
}

impl DynamicWorld {
    /// 只读查询目标 `World` 是否已经绑定动态定义；不修改 `World`，也不暴露绑定内容。
    #[must_use]
    pub fn has_binding(world: &World) -> bool {
        world.get_resource::<ActiveBinding>().is_some()
    }

    /// 在 `World` 首次绑定前显式启用按对齐重排的紧凑动态布局。
    ///
    /// 已存在活跃绑定时拒绝修改，避免已写入组件按新偏移误解码。
    pub fn enable_compact_layout(world: &mut World) -> Result<(), DynamicError> {
        Self::set_layout_mode(world, DynamicLayoutMode::AlignedCompact)
    }

    /// 在 `World` 首次绑定前选择动态布局模式；默认保持原 `FieldId` 升序布局。
    ///
    /// 已存在活跃绑定的 `World` 禁止热切换并返回 [`DynamicError::LayoutModeMismatch`]。
    pub fn set_layout_mode(world: &mut World, mode: DynamicLayoutMode) -> Result<(), DynamicError> {
        if let Some(active) = world.get_resource::<ActiveBinding>() {
            if active.schema.world_id != world.id() {
                return Err(DynamicError::CrossWorld);
            }
            return Err(DynamicError::LayoutModeMismatch);
        }
        if let Some(mut selection) = world.get_resource_mut::<LayoutModeSelection>() {
            selection.mode = mode;
        } else {
            world.insert_resource(LayoutModeSelection { mode });
        }
        Ok(())
    }

    fn selected_layout_mode(world: &World) -> DynamicLayoutMode {
        world
            .get_resource::<LayoutModeSelection>()
            .map_or(DynamicLayoutMode::default(), |selection| selection.mode)
    }

    /// 在目标 `World` 幂等注册并绑定冻结定义。
    ///
    /// 同一 `World` 重复绑定相同定义与布局模式会复用已有注册并返回等价凭据；若该
    /// `World` 已绑定不同定义则返回 [`DynamicError::DefinitionMismatch`]，已绑定不同
    /// 布局模式则返回 [`DynamicError::LayoutModeMismatch`]。
    pub fn bind(world: &mut World, definition: &FrozenDefinition) -> Result<Self, DynamicError> {
        Self::bind_with_order(world, definition, false)
    }

    /// 绑定已编译模拟：在既有动态布局与隐式稳定身份之上接入宿主授权的 typed 原生组件。
    pub fn bind_compiled(
        world: &mut World,
        simulation: &CompiledSimulation,
    ) -> Result<Self, DynamicError> {
        let definition = simulation.definition();
        let registry = simulation.native_registry();
        let world_id = world.id();
        let layout_mode = Self::selected_layout_mode(world);
        if let Some(schema) = world
            .get_resource::<ActiveBinding>()
            .map(|active| Arc::clone(&active.schema))
        {
            if schema.world_id != world_id {
                return Err(DynamicError::CrossWorld);
            }
            if schema.definition != *definition {
                return Err(DynamicError::DefinitionMismatch);
            }
            if schema.layout_mode != layout_mode {
                return Err(DynamicError::LayoutModeMismatch);
            }
            validate_native_reuse(world, &schema, registry)?;
            return Ok(Self { schema });
        }

        validate_compiled_natives(definition, registry)?;
        let signature = native_signature(registry);
        let bindings = registry.register_world(world);
        let native = NativeRuntime {
            registry: registry.clone(),
            bindings,
            signature,
        };
        let schema = Arc::new(build_schema(
            world,
            definition,
            false,
            layout_mode,
            Some(&native),
        )?);
        world.insert_resource(ActiveBinding {
            schema: schema.clone(),
        });
        Ok(Self { schema })
    }

    fn bind_with_order(
        world: &mut World,
        definition: &FrozenDefinition,
        reverse_registration: bool,
    ) -> Result<Self, DynamicError> {
        let world_id = world.id();
        let layout_mode = Self::selected_layout_mode(world);
        if let Some(active) = world.get_resource::<ActiveBinding>() {
            if active.schema.world_id != world_id {
                return Err(DynamicError::CrossWorld);
            }
            if active.schema.definition != *definition {
                return Err(DynamicError::DefinitionMismatch);
            }
            if active.schema.layout_mode != layout_mode {
                return Err(DynamicError::LayoutModeMismatch);
            }
            return Ok(Self {
                schema: active.schema.clone(),
            });
        }

        let schema = Arc::new(build_schema(
            world,
            definition,
            reverse_registration,
            layout_mode,
            None,
        )?);
        world.insert_resource(ActiveBinding {
            schema: schema.clone(),
        });
        Ok(Self { schema })
    }

    fn check_world(&self, world: &World) -> Result<(), DynamicError> {
        if world.id() != self.schema.world_id {
            return Err(DynamicError::CrossWorld);
        }
        let Some(active) = world.get_resource::<ActiveBinding>() else {
            return Err(DynamicError::StaleBinding);
        };
        if !Arc::ptr_eq(&active.schema, &self.schema) {
            return Err(DynamicError::StaleBinding);
        }
        Ok(())
    }

    fn binding(&self, type_id: StableTypeId) -> Result<&ComponentBinding, DynamicError> {
        self.schema
            .components
            .get(&type_id)
            .ok_or(DynamicError::UnknownComponent(type_id))
    }

    /// 查询实体是否带有该动态组件。
    pub fn has_component(
        &self,
        world: &World,
        entity: Entity,
        type_id: StableTypeId,
    ) -> Result<bool, DynamicError> {
        self.check_world(world)?;
        let binding = self.binding(type_id)?;
        if world.get_entity(entity).is_err() {
            return Err(DynamicError::MissingEntity);
        }
        Ok(binding.local.contains(world, entity))
    }

    /// 按稳定类型 ID 与字段 ID 读取字段值。
    pub fn read_field(
        &self,
        world: &World,
        entity: Entity,
        type_id: StableTypeId,
        field_id: FieldId,
    ) -> Result<DynamicValue, DynamicError> {
        self.check_world(world)?;
        let binding = self.binding(type_id)?;
        let Some(field_plan) = binding.field(field_id) else {
            return Err(DynamicError::UnknownField {
                type_id,
                field: field_id,
            });
        };
        if world.get_entity(entity).is_err() {
            return Err(DynamicError::MissingEntity);
        }
        match &binding.storage {
            StoragePlan::Dynamic(_) => {
                let decoded = binding.local.with_bytes(world, entity, |bytes| {
                    layout::decode_field(field_plan, type_id, field_id, bytes)
                });
                decoded.ok_or(DynamicError::MissingComponent { type_id })?
            }
            StoragePlan::NativeIdentity { .. } => {
                let id = binding
                    .local
                    .read_identity(world, entity)
                    .ok_or(DynamicError::MissingComponent { type_id })?;
                Ok(DynamicValue::StableEntityId(id))
            }
            StoragePlan::Native { .. } => {
                if !binding.local.contains(world, entity) {
                    return Err(DynamicError::MissingComponent { type_id });
                }
                let registry = self
                    .schema
                    .native_registry()
                    .ok_or(DynamicError::MissingNativeBinding { type_id })?;
                let value = registry
                    .read_world(type_id, world, entity, field_id)
                    .ok_or(DynamicError::NativeReadFailed {
                        type_id,
                        field: field_id,
                    })?;
                Ok(match value {
                    FieldValue::I32(value) => DynamicValue::I32(value),
                    FieldValue::Bool(value) => DynamicValue::Bool(value),
                })
            }
        }
    }

    fn write_plan(
        &self,
        type_id: StableTypeId,
        field_id: FieldId,
    ) -> Result<(&ComponentBinding, &layout::FieldPlan), DynamicError> {
        let binding = self.binding(type_id)?;
        let Some(field_plan) = binding.field(field_id) else {
            return Err(DynamicError::UnknownField {
                type_id,
                field: field_id,
            });
        };
        if binding.access != Access::ReadWrite {
            return Err(DynamicError::ReadOnly {
                type_id,
                field: Some(field_id),
            });
        }
        let StoragePlan::Dynamic(_) = &binding.storage else {
            return Err(DynamicError::ReadOnly {
                type_id,
                field: Some(field_id),
            });
        };
        Ok((binding, field_plan))
    }

    fn validate_write_parts(
        &self,
        world: &World,
        entity: Entity,
        type_id: StableTypeId,
        field_id: FieldId,
        value: FieldValue,
    ) -> Result<(&ComponentBinding, &layout::FieldPlan), DynamicError> {
        self.check_world(world)?;
        let (binding, field_plan) = self.write_plan(type_id, field_id)?;
        if world.get_entity(entity).is_err() {
            return Err(DynamicError::MissingEntity);
        }
        if !binding.local.contains(world, entity) {
            return Err(DynamicError::MissingComponent { type_id });
        }
        layout::validate_field(field_plan, type_id, field_id, value)?;
        Ok((binding, field_plan))
    }

    /// 在一次独占 Bevy 系统调用内预检并提交。只缓存布局引用，绝不跨实体持有 ECS 借用。
    /// 失败下标对应输入命令顺序；空批也会核对 World 绑定。
    pub(crate) fn commit_fields(
        &self,
        world: &mut World,
        writes: impl ExactSizeIterator<Item = (Entity, StableTypeId, FieldId, FieldValue)>,
    ) -> Result<(), (usize, DynamicError)> {
        self.check_world(world).map_err(|error| (0, error))?;
        let mut prepared = Vec::with_capacity(writes.len());
        let mut cached = None;
        for (index, (entity, ty, field, value)) in writes.enumerate() {
            let (binding, plan) = match cached {
                Some((key, parts)) if key == (ty, field) => parts,
                _ => {
                    let parts = self.write_plan(ty, field).map_err(|e| (index, e))?;
                    cached = Some(((ty, field), parts));
                    parts
                }
            };
            let previous = binding
                .local
                .with_bytes(world, entity, |bytes| {
                    layout::validate_field(plan, ty, field, value)?;
                    match layout::decode_field(plan, ty, field, bytes)? {
                        DynamicValue::I32(v) => Ok(FieldValue::I32(v)),
                        DynamicValue::Bool(v) => Ok(FieldValue::Bool(v)),
                        DynamicValue::StableEntityId(_) => Err(DynamicError::AdapterRejected),
                    }
                })
                .ok_or_else(|| {
                    let error = if world.get_entity(entity).is_err() {
                        DynamicError::MissingEntity
                    } else {
                        DynamicError::MissingComponent { type_id: ty }
                    };
                    (index, error)
                })?
                .map_err(|e| (index, e))?;
            prepared.push((entity, binding, plan, ty, field, value, previous));
        }
        let apply = |world: &mut World, index: usize, rollback: bool| {
            let (entity, binding, plan, ty, field, value, previous) = prepared[index];
            binding
                .local
                .with_bytes_mut(world, entity, |bytes| {
                    layout::encode_field(
                        plan,
                        ty,
                        field,
                        if rollback { previous } else { value },
                        bytes,
                    )
                })
                .ok_or(DynamicError::AdapterRejected)?
        };
        for index in 0..prepared.len() {
            if let Err(error) = apply(world, index, false) {
                for back in (0..index).rev() {
                    let _ = apply(world, back, true);
                }
                return Err((index, error));
            }
        }
        Ok(())
    }

    /// 无副作用预检写入：类型、范围、只读、实体与组件存在性均与 [`Self::write_field`]
    /// 共享校验，但不修改组件字节或变更标记。
    pub fn validate_write(
        &self,
        world: &World,
        entity: Entity,
        type_id: StableTypeId,
        field_id: FieldId,
        value: FieldValue,
    ) -> Result<(), DynamicError> {
        self.validate_write_parts(world, entity, type_id, field_id, value)
            .map(|_| ())
    }

    /// 按稳定类型 ID 与字段 ID 写入字段值，执行类型、范围与只读校验。
    pub fn write_field(
        &self,
        world: &mut World,
        entity: Entity,
        type_id: StableTypeId,
        field_id: FieldId,
        value: FieldValue,
    ) -> Result<(), DynamicError> {
        let (binding, field_plan) =
            self.validate_write_parts(world, entity, type_id, field_id, value)?;
        binding
            .local
            .with_bytes_mut(world, entity, |bytes| {
                layout::encode_field(field_plan, type_id, field_id, value, bytes)
            })
            .ok_or(DynamicError::AdapterRejected)?
    }

    /// 以字段默认值添加动态组件；已存在时保持不变并返回 `false`。
    pub fn add_component(
        &self,
        world: &mut World,
        entity: Entity,
        type_id: StableTypeId,
    ) -> Result<bool, DynamicError> {
        self.check_world(world)?;
        let binding = self.binding(type_id)?;
        if binding.access != Access::ReadWrite {
            return Err(DynamicError::ReadOnly {
                type_id,
                field: None,
            });
        }
        let StoragePlan::Dynamic(layout) = &binding.storage else {
            return Err(DynamicError::ReadOnly {
                type_id,
                field: None,
            });
        };
        if world.get_entity(entity).is_err() {
            return Err(DynamicError::MissingEntity);
        }
        if binding.local.contains(world, entity) {
            return Ok(false);
        }
        if !binding
            .local
            .insert_bytes(world, entity, layout.defaults.clone())
        {
            return Err(DynamicError::AdapterRejected);
        }
        Ok(true)
    }

    /// 移除动态组件；原本存在返回 `true`。只读/原生身份组件拒绝移除。
    pub fn remove_component(
        &self,
        world: &mut World,
        entity: Entity,
        type_id: StableTypeId,
    ) -> Result<bool, DynamicError> {
        self.check_world(world)?;
        let binding = self.binding(type_id)?;
        if binding.access != Access::ReadWrite
            || !matches!(&binding.storage, StoragePlan::Dynamic(_))
        {
            return Err(DynamicError::ReadOnly {
                type_id,
                field: None,
            });
        }
        if world.get_entity(entity).is_err() {
            return Err(DynamicError::MissingEntity);
        }
        Ok(binding.local.remove(world, entity))
    }

    /// 按原型创建无坐标实体，并由 [`StableIdAllocator`] 分配单调不复用的稳定身份。
    ///
    /// 创建前会把发号器与 `World` 中现有 `StableEntityId` 的最大值同步；删除实体后
    /// 旧 ID 不会再次分配，发号器到达 `u64::MAX` 时直接拒绝且不 panic。M3 读档恢复
    /// 旧 ID 将来另走私有恢复路径，不通过此权威创建入口。
    pub fn spawn_from_prototype(
        &self,
        world: &mut World,
        prototype_id: &str,
    ) -> Result<(Entity, StableEntityId), DynamicError> {
        self.check_world(world)?;
        let prototype = self
            .schema
            .definition
            .prototype(prototype_id)
            .ok_or_else(|| DynamicError::UnknownPrototype(prototype_id.to_string()))?;

        let mut prepared = Vec::with_capacity(prototype.components.len());
        for (component_name, selection) in &prototype.components {
            let component = self
                .schema
                .definition
                .component(component_name)
                .ok_or_else(|| {
                    DynamicError::InvalidDefinition(format!(
                        "原型 {prototype_id} 引用了未声明组件 {component_name}"
                    ))
                })?;
            let binding = self.binding(component.type_id)?;
            if !selection.values.is_empty() && binding.access != Access::ReadWrite {
                let field_id = selection
                    .values
                    .keys()
                    .next()
                    .and_then(|name| component.field(name))
                    .map(|field| field.id);
                return Err(DynamicError::ReadOnly {
                    type_id: component.type_id,
                    field: field_id,
                });
            }
            match &binding.storage {
                StoragePlan::NativeIdentity { .. } => {
                    // 身份值由发号器提供，原型值已在上面拒绝。
                    continue;
                }
                StoragePlan::Native { .. } => {
                    return Err(DynamicError::NativeConstructUnavailable {
                        type_id: component.type_id,
                    });
                }
                StoragePlan::Dynamic(layout) => {
                    let mut bytes = layout.defaults.clone();
                    for (field_name, value) in &selection.values {
                        let field = component.field(field_name).ok_or_else(|| {
                            DynamicError::UnknownFieldName {
                                component: component.id.clone(),
                                field: field_name.clone(),
                            }
                        })?;
                        let field_plan =
                            binding.field(field.id).ok_or(DynamicError::UnknownField {
                                type_id: component.type_id,
                                field: field.id,
                            })?;
                        layout::encode_field(
                            field_plan,
                            component.type_id,
                            field.id,
                            *value,
                            &mut bytes,
                        )?;
                    }
                    prepared.push((binding.local, bytes));
                }
            }
        }

        let stable_id = allocate_stable_id(world)?;
        let entity = world.spawn_empty().id();
        if !self
            .schema
            .identity
            .insert_identity(world, entity, stable_id)
        {
            world.despawn(entity);
            return Err(DynamicError::AdapterRejected);
        }
        for (local, bytes) in prepared {
            if !local.insert_bytes(world, entity, bytes) {
                world.despawn(entity);
                return Err(DynamicError::AdapterRejected);
            }
        }
        Ok((entity, stable_id))
    }

    /// 生成只读查询视图，供规则执行器观察阶段使用。
    pub fn read_only<'a>(&'a self, world: &'a World) -> Result<ReadOnlyView<'a>, DynamicError> {
        self.check_world(world)?;
        Ok(ReadOnlyView {
            binding: self,
            world,
        })
    }
}

/// 规则执行器等只能读取的动态字段查询接口。
pub struct ReadOnlyView<'a> {
    binding: &'a DynamicWorld,
    world: &'a World,
}

impl ReadOnlyView<'_> {
    /// 查询实体是否带有该动态组件。
    pub fn has_component(
        &self,
        entity: Entity,
        type_id: StableTypeId,
    ) -> Result<bool, DynamicError> {
        self.binding.has_component(self.world, entity, type_id)
    }

    /// 按稳定类型 ID 与字段 ID 只读查询字段值。
    pub fn read_field(
        &self,
        entity: Entity,
        type_id: StableTypeId,
        field_id: FieldId,
    ) -> Result<DynamicValue, DynamicError> {
        self.binding
            .read_field(self.world, entity, type_id, field_id)
    }

    /// 只读查询实体的原生稳定身份。
    pub fn stable_entity_id(&self, entity: Entity) -> Result<StableEntityId, DynamicError> {
        self.binding.check_world(self.world)?;
        self.world
            .get_entity(entity)
            .map_err(|_| DynamicError::MissingEntity)?
            .get::<StableEntityId>()
            .copied()
            .ok_or(DynamicError::MissingComponent {
                type_id: crate::definition::ENGINE_IDENTITY_TYPE_ID,
            })
    }
}

fn build_schema(
    world: &mut World,
    definition: &FrozenDefinition,
    reverse_registration: bool,
    layout_mode: DynamicLayoutMode,
    native: Option<&NativeRuntime>,
) -> Result<Schema, DynamicError> {
    let mut planned = Vec::new();
    let mut seen_types = BTreeSet::new();
    let mut seen_identity = false;
    for component in definition.components() {
        if !seen_types.insert(component.type_id) {
            return Err(DynamicError::InvalidDefinition(format!(
                "重复稳定类型 ID {}",
                component.type_id.get()
            )));
        }
        let plan = match &component.binding {
            Some(binding) if binding.name == STABLE_ENTITY_ID_BINDING => {
                layout::plan_component(component, layout_mode)?
            }
            Some(_) => {
                let runtime = native.ok_or(DynamicError::MissingNativeBinding {
                    type_id: component.type_id,
                })?;
                validate_native_component(component, &runtime.registry)?;
                layout::plan_native_component(component)?
            }
            None => layout::plan_component(component, layout_mode)?,
        };
        if matches!(&plan.storage, StoragePlan::NativeIdentity { .. }) {
            if seen_identity {
                return Err(DynamicError::InvalidDefinition(
                    "定义包含多个原生身份绑定".to_string(),
                ));
            }
            seen_identity = true;
        }
        planned.push(PlannedComponent {
            type_id: component.type_id,
            plan,
        });
    }
    planned.sort_by_key(|component| component.type_id);
    if reverse_registration {
        planned.reverse();
    }

    // 内部 StableEntityId 访问始终注册，但不加入内容 schema.components，
    // 未声明 engine:identity 的定义仍不能暴露其字段。
    let identity = LocalComponent::register_native_identity(world);
    let mut components = BTreeMap::new();
    for planned_component in planned {
        let local = match &planned_component.plan.storage {
            StoragePlan::Dynamic(layout) => LocalComponent::register_dynamic(
                world,
                planned_component
                    .plan
                    .descriptor_name
                    .clone()
                    .unwrap_or_default(),
                layout.size,
                planned_component.plan.access == Access::ReadWrite,
            ),
            StoragePlan::NativeIdentity { .. } => identity,
            StoragePlan::Native { .. } => {
                let runtime = native.ok_or(DynamicError::MissingNativeBinding {
                    type_id: planned_component.type_id,
                })?;
                LocalComponent::bind_native(world, &runtime.bindings, planned_component.type_id)
                    .ok_or(DynamicError::NativeBindingMismatch {
                        type_id: planned_component.type_id,
                    })?
            }
        };
        let binding = ComponentBinding {
            access: planned_component.plan.access,
            storage: planned_component.plan.storage,
            local,
        };
        components.insert(planned_component.type_id, binding);
    }
    Ok(Schema {
        world_id: world.id(),
        definition: definition.clone(),
        layout_mode,
        components,
        identity,
        native: native.cloned(),
    })
}

fn native_signature(registry: &NativeHostRegistry) -> Vec<NativeSpecSignature> {
    let mut specs: Vec<_> = registry.specs().collect();
    specs.sort_by(|a, b| {
        (a.type_id.get(), a.binding.as_str()).cmp(&(b.type_id.get(), b.binding.as_str()))
    });
    specs
        .into_iter()
        .map(|spec| {
            let mut fields: Vec<_> = spec
                .fields
                .iter()
                .map(|field| NativeFieldSignature {
                    name: field.name.clone(),
                    id: field.id,
                    field_type: field.field_type,
                })
                .collect();
            fields
                .sort_by(|a, b| (a.id.get(), a.name.as_str()).cmp(&(b.id.get(), b.name.as_str())));
            NativeSpecSignature {
                binding: spec.binding.clone(),
                component_id: spec.component_id.clone(),
                type_id: spec.type_id,
                schema_version: spec.schema_version,
                fields,
            }
        })
        .collect()
}

fn validate_native_component(
    component: &crate::definition::ComponentDefinition,
    registry: &NativeHostRegistry,
) -> Result<(), DynamicError> {
    let Some(binding) = &component.binding else {
        return Err(DynamicError::InvalidDefinition(format!(
            "组件 {} 缺少原生绑定",
            component.id
        )));
    };
    let spec =
        registry
            .spec_by_binding(&binding.name)
            .ok_or(DynamicError::MissingNativeBinding {
                type_id: component.type_id,
            })?;
    if spec.component_id != component.id
        || spec.type_id != component.type_id
        || spec.schema_version != component.version
        || component.access != Access::ReadOnly
    {
        return Err(DynamicError::NativeBindingMismatch {
            type_id: component.type_id,
        });
    }
    for field in component.fields.values() {
        let Some(spec_field) = spec.field(field.id) else {
            return Err(DynamicError::NativeBindingMismatch {
                type_id: component.type_id,
            });
        };
        if spec_field.name != field.name || spec_field.field_type.value_type() != field.value_type {
            return Err(DynamicError::NativeBindingMismatch {
                type_id: component.type_id,
            });
        }
    }
    if component.persist {
        if !registry.can_construct(component.type_id) {
            return Err(DynamicError::MissingNativeBinding {
                type_id: component.type_id,
            });
        }
        if spec.fields.len() != component.fields.len()
            || !spec.fields.iter().all(|field| {
                component.fields.values().any(|exposed| {
                    exposed.id == field.id
                        && exposed.name == field.name
                        && exposed.value_type == field.field_type.value_type()
                })
            })
        {
            return Err(DynamicError::NativeBindingMismatch {
                type_id: component.type_id,
            });
        }
    }
    Ok(())
}

fn validate_compiled_natives(
    definition: &FrozenDefinition,
    registry: &NativeHostRegistry,
) -> Result<(), DynamicError> {
    for component in definition.components() {
        let Some(binding) = &component.binding else {
            continue;
        };
        if binding.name == STABLE_ENTITY_ID_BINDING {
            continue;
        }
        validate_native_component(component, registry)?;
    }
    Ok(())
}

fn validate_native_reuse(
    world: &mut World,
    schema: &Schema,
    registry: &NativeHostRegistry,
) -> Result<(), DynamicError> {
    let new_signature = native_signature(registry);
    let old_signature = schema
        .native
        .as_ref()
        .map(|native| native.signature.as_slice())
        .unwrap_or(&[]);
    let same_accessors = schema
        .native
        .as_ref()
        .map(|native| native.registry.same_accessors(registry))
        .unwrap_or_else(|| registry.specs().next().is_none());
    if !same_accessors || new_signature != old_signature {
        let type_id = new_signature
            .first()
            .map(|spec| spec.type_id)
            .or_else(|| old_signature.first().map(|spec| spec.type_id))
            .unwrap_or(StableTypeId::INVALID);
        return Err(DynamicError::NativeBindingMismatch { type_id });
    }
    if let Some(first) = new_signature.first() {
        let old_bindings = schema
            .native
            .as_ref()
            .map(|native| &native.bindings)
            .ok_or(DynamicError::NativeBindingMismatch {
                type_id: first.type_id,
            })?;
        let fresh = registry.register_world(world);
        for spec in &new_signature {
            let old_id = old_bindings.component_id_in(world, spec.type_id);
            let new_id = fresh.component_id_in(world, spec.type_id);
            if old_id.is_none() || old_id != new_id {
                return Err(DynamicError::NativeBindingMismatch {
                    type_id: spec.type_id,
                });
            }
        }
    }
    Ok(())
}

/// 同步发号器与现有实体的最大稳定 ID，再单调分配一个新 ID（拒绝 `u64::MAX`）。
fn allocate_stable_id(world: &mut World) -> Result<StableEntityId, DynamicError> {
    let mut next = world
        .get_resource::<StableIdAllocator>()
        .map_or(1, StableIdAllocator::next_id)
        .max(1);
    for entity_ref in world.iter_entities() {
        if let Some(id) = entity_ref.get::<StableEntityId>() {
            let candidate =
                id.0.checked_add(1)
                    .ok_or(DynamicError::StableEntityIdExhausted)?;
            if candidate > next {
                next = candidate;
            }
        }
    }
    if next == u64::MAX {
        return Err(DynamicError::StableEntityIdExhausted);
    }
    if world.get_resource::<StableIdAllocator>().is_none() {
        world.init_resource::<StableIdAllocator>();
    }
    let mut allocator = world
        .get_resource_mut::<StableIdAllocator>()
        .ok_or(DynamicError::AdapterRejected)?;
    allocator.restore(next);
    let allocated = allocator.allocate();
    debug_assert!(allocated.0 != u64::MAX);
    Ok(allocated)
}
