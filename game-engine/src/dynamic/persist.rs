//! 动态组件的 M3 逻辑快照捕获与恢复（仅 ECS 接入，不接计时器/调度）。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use bevy::ecs::entity::Entity;
use bevy::ecs::resource::IsResource;
use bevy::ecs::world::World;

use crate::definition::{ComponentDefinition, FieldId, FieldValue, StableTypeId, ValueType};
use crate::identity::{StableEntityId, StableIdAllocator};
use crate::snapshot::{
    ComponentSnapshot, EntitySnapshot, FieldSnapshot, FieldValue as SnapshotFieldValue,
    GlobalSnapshot, SnapshotError, MAX_COMPONENTS_PER_ENTITY, MAX_ENTITIES,
    MAX_FIELDS_PER_COMPONENT,
};

use super::adapter::LocalComponent;
use super::layout::{self, FieldEncoding, StoragePlan};
use super::{DynamicError, DynamicValue, DynamicWorld};

#[path = "persist_archetype.rs"]
mod archetype_capture;

/// 逻辑快照捕获/恢复错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PersistError {
    /// 动态绑定校验失败。
    Dynamic(DynamicError),
    /// 快照自身的预算或结构校验失败。
    Snapshot(SnapshotError),
    /// 恢复目标 World 不是空模拟 World。
    WorldNotEmpty,
    /// Bevy 资源实体携带了稳定身份。
    ResourceEntityHasStableId(StableEntityId),
    /// Bevy 资源实体携带了动态模拟组件。
    ResourceEntityHasDynamicState { type_id: StableTypeId },
    /// 实体带有动态组件却缺少稳定身份。
    MissingStableEntityId { component: StableTypeId },
    /// 捕获时发现非法稳定身份 0。
    InvalidStableEntityId(StableEntityId),
    /// 捕获时发现重复稳定身份。
    DuplicateStableEntityId(StableEntityId),
    /// 动态组件未声明持久化，无法保证续跑。
    NonPersistentDynamicState { type_id: StableTypeId },
    /// 当前世界含尚未支持持久化的宿主原生组件。
    NativePersistenceUnsupported { type_id: StableTypeId },
    /// 原生组件 getter 读取失败。
    NativeReadFailed {
        type_id: StableTypeId,
        field: FieldId,
    },
    /// 受信原生恢复构造器拒绝或返回错误。
    NativeRestoreFailed {
        type_id: StableTypeId,
        message: String,
    },
    /// 快照中出现当前 schema 未知的组件类型。
    UnknownComponent { type_id: StableTypeId },
    /// 快照试图把原生身份当作普通动态组件恢复。
    NotDynamicComponent { type_id: StableTypeId },
    /// 快照组件版本与当前 schema 不一致。
    ComponentVersionMismatch {
        type_id: StableTypeId,
        expected: u32,
        actual: u32,
    },
    /// 快照缺少当前 schema 要求的字段。
    MissingField {
        type_id: StableTypeId,
        field: FieldId,
    },
    /// 快照包含当前 schema 未声明的字段。
    UnknownField {
        type_id: StableTypeId,
        field: FieldId,
    },
    /// 快照字段值与当前 schema 类型不一致。
    FieldTypeMismatch {
        type_id: StableTypeId,
        field: FieldId,
    },
    /// 快照字段值超出当前 schema 的 min/max。
    FieldOutOfRange {
        type_id: StableTypeId,
        field: FieldId,
        value: i32,
        min: Option<i32>,
        max: Option<i32>,
    },
    /// 内部适配层拒绝恢复操作。
    AdapterRejected,
}

impl fmt::Display for PersistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dynamic(error) => write!(f, "动态组件错误：{error}"),
            Self::Snapshot(error) => write!(f, "快照错误：{error}"),
            Self::WorldNotEmpty => write!(f, "恢复目标 World 必须为空"),
            Self::ResourceEntityHasStableId(id) => {
                write!(f, "Bevy 资源实体携带稳定身份 {}", id.0)
            }
            Self::ResourceEntityHasDynamicState { type_id } => {
                write!(f, "Bevy 资源实体携带动态模拟组件 {type_id}")
            }
            Self::MissingStableEntityId { component } => {
                write!(f, "实体带有组件 {component} 却缺少 StableEntityId")
            }
            Self::InvalidStableEntityId(id) => write!(f, "非法稳定实体身份 {}", id.0),
            Self::DuplicateStableEntityId(id) => write!(f, "重复稳定实体身份 {}", id.0),
            Self::NonPersistentDynamicState { type_id } => {
                write!(
                    f,
                    "组件 {type_id} 为持久动态状态但未声明 persist，拒绝静默丢弃"
                )
            }
            Self::NativePersistenceUnsupported { type_id } => {
                write!(f, "原生组件 {type_id} 尚不支持持久化，拒绝静默丢弃")
            }
            Self::NativeReadFailed { type_id, field } => {
                write!(f, "原生组件 {type_id} 字段 {field} 读取失败")
            }
            Self::NativeRestoreFailed { type_id, message } => {
                write!(f, "原生组件 {type_id} 恢复构造失败：{message}")
            }
            Self::UnknownComponent { type_id } => write!(f, "快照包含未知组件类型 {type_id}"),
            Self::NotDynamicComponent { type_id } => {
                write!(f, "组件 {type_id} 不是可恢复的动态组件")
            }
            Self::ComponentVersionMismatch {
                type_id,
                expected,
                actual,
            } => write!(
                f,
                "组件 {type_id} 版本不匹配：期望 {expected}，快照 {actual}"
            ),
            Self::MissingField { type_id, field } => {
                write!(f, "组件 {type_id} 缺少字段 {field}")
            }
            Self::UnknownField { type_id, field } => {
                write!(f, "组件 {type_id} 包含未知字段 {field}")
            }
            Self::FieldTypeMismatch { type_id, field } => {
                write!(f, "组件 {type_id} 字段 {field} 类型不匹配")
            }
            Self::FieldOutOfRange {
                type_id,
                field,
                value,
                min,
                max,
            } => write!(
                f,
                "组件 {type_id} 字段 {field} 的值 {value} 超出范围 [{min:?}, {max:?}]"
            ),
            Self::AdapterRejected => write!(f, "动态组件适配层拒绝持久化恢复"),
        }
    }
}

impl std::error::Error for PersistError {}

fn component_definitions(
    world_schema: &super::Schema,
) -> BTreeMap<StableTypeId, &ComponentDefinition> {
    world_schema
        .definition
        .components()
        .map(|component| (component.type_id, component))
        .collect()
}

fn over_budget(what: &'static str) -> PersistError {
    PersistError::Snapshot(SnapshotError::OverBudget(what))
}

fn ordered_snapshot_entities<'a>(
    snapshot: &'a GlobalSnapshot,
    ordered: &[StableEntityId],
) -> Result<Vec<&'a EntitySnapshot>, PersistError> {
    let mut remaining: BTreeMap<u64, &'a EntitySnapshot> = snapshot
        .entities
        .iter()
        .map(|entity| (entity.id.0, entity))
        .collect();
    let mut selected = Vec::with_capacity(snapshot.entities.len());
    let mut seen = BTreeSet::new();
    for &id in ordered {
        if id.0 == 0 {
            return Err(PersistError::Snapshot(SnapshotError::Invalid(
                "有序主体 ID 不能为 0".into(),
            )));
        }
        if !seen.insert(id.0) {
            return Err(PersistError::Snapshot(SnapshotError::Invalid(format!(
                "重复有序主体 ID {}",
                id.0
            ))));
        }
        let Some(entity) = remaining.remove(&id.0) else {
            return Err(PersistError::Snapshot(SnapshotError::Invalid(format!(
                "有序主体引用不存在的实体 {}",
                id.0
            ))));
        };
        selected.push(entity);
    }
    let mut rest: Vec<&'a EntitySnapshot> = remaining.into_values().collect();
    rest.sort_by_key(|entity| entity.id.0);
    selected.extend(rest);
    Ok(selected)
}

type NativeFields = BTreeMap<FieldId, FieldValue>;
type NativeInsert = Box<dyn FnOnce(&mut World, Entity) + Send>;
type NativeConstruct = Option<Result<NativeInsert, String>>;

enum PreparedComponent {
    Dynamic {
        local: LocalComponent,
        bytes: Vec<u8>,
    },
    Native(NativeInsert),
}

struct PreparedEntity {
    id: StableEntityId,
    components: Vec<PreparedComponent>,
}

fn native_persistable(
    definition: &ComponentDefinition,
    registry: Option<&crate::definition::NativeHostRegistry>,
    type_id: StableTypeId,
) -> bool {
    let Some(registry) = registry else {
        return false;
    };
    if !definition.persist || !registry.can_construct(type_id) {
        return false;
    }
    let Some(spec) = registry.spec_by_type_id(type_id) else {
        return false;
    };
    spec.is_persistent()
        && spec.fields.len() == definition.fields.len()
        && spec.fields.iter().all(|field| {
            definition.fields.values().any(|exposed| {
                exposed.id == field.id
                    && exposed.name == field.name
                    && exposed.value_type == field.field_type.value_type()
            })
        })
}

fn field_error(type_id: StableTypeId, field: FieldId, error: DynamicError) -> PersistError {
    match error {
        DynamicError::OutOfRange {
            value, min, max, ..
        } => PersistError::FieldOutOfRange {
            type_id,
            field,
            value,
            min,
            max,
        },
        DynamicError::WrongType { .. } | DynamicError::ReadOnly { .. } => {
            PersistError::FieldTypeMismatch { type_id, field }
        }
        other => PersistError::Dynamic(other),
    }
}

impl DynamicWorld {
    /// 捕获所有带稳定身份的常驻模拟实体及其持久动态组件。
    ///
    /// 实体按 `StableEntityId` 升序，组件按 `StableTypeId` 升序，字段按 `FieldId`
    /// 升序。缺少稳定身份、身份为 0/重复，或存在未声明 `persist` 的动态组件时拒绝，
    /// 不静默丢弃状态。身份由 `EntitySnapshot::id` 单独保存，不作为普通组件编码。
    pub fn capture_entities(&self, world: &World) -> Result<Vec<EntitySnapshot>, PersistError> {
        self.check_world(world).map_err(PersistError::Dynamic)?;
        let definitions = component_definitions(&self.schema);
        let registry = self.schema.native_registry();
        for (&type_id, binding) in &self.schema.components {
            if !matches!(&binding.storage, StoragePlan::Native { .. }) {
                continue;
            }
            let definition = definitions
                .get(&type_id)
                .ok_or(PersistError::UnknownComponent { type_id })?;
            if !native_persistable(definition, registry, type_id) {
                return Err(PersistError::NativePersistenceUnsupported { type_id });
            }
        }
        let mut seen_ids = BTreeSet::new();
        let mut captured = Vec::new();

        for entity_ref in world.iter_entities() {
            let entity = entity_ref.id();
            let is_resource = entity_ref.contains::<IsResource>();
            let identity = entity_ref.get::<StableEntityId>().copied();
            let present_state = |world: &World| {
                self.schema
                    .components
                    .iter()
                    .find_map(|(&type_id, binding)| match &binding.storage {
                        StoragePlan::Dynamic(_) | StoragePlan::Native { .. }
                            if binding.local.contains(world, entity) =>
                        {
                            Some(type_id)
                        }
                        _ => None,
                    })
            };

            if is_resource {
                if let Some(id) = identity {
                    return Err(PersistError::ResourceEntityHasStableId(id));
                }
                if let Some(type_id) = present_state(world) {
                    return Err(PersistError::ResourceEntityHasDynamicState { type_id });
                }
                continue;
            }

            let Some(id) = identity else {
                if let Some(component) = present_state(world) {
                    return Err(PersistError::MissingStableEntityId { component });
                }
                continue;
            };
            if id.0 == 0 {
                return Err(PersistError::InvalidStableEntityId(id));
            }
            if !seen_ids.insert(id.0) {
                return Err(PersistError::DuplicateStableEntityId(id));
            }
            if captured.len() >= MAX_ENTITIES {
                return Err(over_budget("entities"));
            }

            let mut components = Vec::new();
            for (&type_id, binding) in &self.schema.components {
                let definition = definitions
                    .get(&type_id)
                    .ok_or(PersistError::UnknownComponent { type_id })?;
                match &binding.storage {
                    StoragePlan::NativeIdentity { .. } => continue,
                    StoragePlan::Native { .. } => {
                        if !binding.local.contains(world, entity) {
                            continue;
                        }
                        if !definition.persist {
                            return Err(PersistError::NativePersistenceUnsupported { type_id });
                        }
                        if components.len() >= MAX_COMPONENTS_PER_ENTITY {
                            return Err(over_budget("components"));
                        }
                        if definition.fields.len() > MAX_FIELDS_PER_COMPONENT {
                            return Err(over_budget("fields"));
                        }
                        let registry = registry
                            .ok_or(PersistError::NativePersistenceUnsupported { type_id })?;
                        let mut ordered: Vec<_> = definition.fields.values().collect();
                        ordered.sort_by_key(|field| field.id);
                        let mut fields = Vec::with_capacity(ordered.len());
                        for field in ordered {
                            let value = registry
                                .read_world(type_id, world, entity, field.id)
                                .ok_or(PersistError::NativeReadFailed {
                                    type_id,
                                    field: field.id,
                                })?;
                            let value = match value {
                                FieldValue::I32(value) => SnapshotFieldValue::I32(value),
                                FieldValue::Bool(value) => SnapshotFieldValue::Bool(value),
                            };
                            fields.push(FieldSnapshot {
                                field_id: field.id,
                                value,
                            });
                        }
                        components.push(ComponentSnapshot {
                            type_id,
                            version: definition.version,
                            fields,
                        });
                    }
                    StoragePlan::Dynamic(layout) => {
                        if !binding.local.contains(world, entity) {
                            continue;
                        }
                        if !definition.persist {
                            return Err(PersistError::NonPersistentDynamicState { type_id });
                        }
                        if components.len() >= MAX_COMPONENTS_PER_ENTITY {
                            return Err(over_budget("components"));
                        }
                        if layout.fields.len() > MAX_FIELDS_PER_COMPONENT {
                            return Err(over_budget("fields"));
                        }
                        let fields = binding
                            .local
                            .with_bytes(world, entity, |bytes| {
                                let mut fields = Vec::with_capacity(layout.fields.len());
                                for (&field_id, plan) in &layout.fields {
                                    let value =
                                        match layout::decode_field(plan, type_id, field_id, bytes)
                                            .map_err(PersistError::Dynamic)?
                                        {
                                            DynamicValue::I32(value) => {
                                                SnapshotFieldValue::I32(value)
                                            }
                                            DynamicValue::Bool(value) => {
                                                SnapshotFieldValue::Bool(value)
                                            }
                                            DynamicValue::StableEntityId(_) => {
                                                return Err(PersistError::FieldTypeMismatch {
                                                    type_id,
                                                    field: field_id,
                                                });
                                            }
                                        };
                                    fields.push(FieldSnapshot { field_id, value });
                                }
                                Ok::<_, PersistError>(fields)
                            })
                            .ok_or(PersistError::AdapterRejected)??;
                        components.push(ComponentSnapshot {
                            type_id,
                            version: definition.version,
                            fields,
                        });
                    }
                }
            }
            captured.push(EntitySnapshot { id, components });
        }

        captured.sort_by_key(|entity| entity.id.0);
        Ok(captured)
    }

    /// 在新空且已绑定的候选 World 中恢复实体、动态字段与稳定 ID 发号器。
    ///
    /// 先完整校验快照预算、实体身份、组件类型/版本/字段完整性和字段范围，全部通过
    /// 后才写入 World；任何校验失败都不会遗留半恢复状态或修改原快照。不调用原型出生
    /// 逻辑，也不使用旧 `Entity` / `ComponentId`。
    pub fn restore_entities(
        &self,
        world: &mut World,
        snapshot: &GlobalSnapshot,
    ) -> Result<(), PersistError> {
        self.restore_entities_ordered(world, snapshot, &[])
    }

    /// 内部有序恢复路径：宿主可指定部分主体的相对次序，其余主体按稳定 ID 排后。
    pub(crate) fn restore_entities_ordered(
        &self,
        world: &mut World,
        snapshot: &GlobalSnapshot,
        ordered: &[StableEntityId],
    ) -> Result<(), PersistError> {
        self.check_world(world).map_err(PersistError::Dynamic)?;
        for entity_ref in world.iter_entities() {
            // 插件通过 add_observer 安装的观察者也占用实体。与资源一样，
            // 这些基础设施仍须通过下方稳定身份和模拟组件检查。
            if !entity_ref.contains::<IsResource>()
                && !entity_ref.contains::<bevy::ecs::observer::Observer>()
            {
                return Err(PersistError::WorldNotEmpty);
            }
            let entity = entity_ref.id();
            if let Some(id) = entity_ref.get::<StableEntityId>().copied() {
                return Err(PersistError::ResourceEntityHasStableId(id));
            }
            if let Some((&type_id, _)) = self.schema.components.iter().find(|(_, binding)| {
                !matches!(&binding.storage, StoragePlan::NativeIdentity { .. })
                    && binding.local.contains(world, entity)
            }) {
                return Err(PersistError::ResourceEntityHasDynamicState { type_id });
            }
        }
        snapshot.validate().map_err(PersistError::Snapshot)?;

        let definitions = component_definitions(&self.schema);
        let ordered_entities = ordered_snapshot_entities(snapshot, ordered)?;

        let mut prepared: Vec<PreparedEntity> = Vec::with_capacity(ordered_entities.len());
        for entity in ordered_entities {
            let mut prepared_components = Vec::with_capacity(entity.components.len());
            for component in &entity.components {
                let binding = self.schema.components.get(&component.type_id).ok_or(
                    PersistError::UnknownComponent {
                        type_id: component.type_id,
                    },
                )?;
                let definition =
                    definitions
                        .get(&component.type_id)
                        .ok_or(PersistError::UnknownComponent {
                            type_id: component.type_id,
                        })?;
                match &binding.storage {
                    StoragePlan::NativeIdentity { .. } => {
                        return Err(PersistError::NotDynamicComponent {
                            type_id: component.type_id,
                        });
                    }
                    StoragePlan::Native { .. } => {
                        let registry = self.schema.native_registry().ok_or(
                            PersistError::Dynamic(DynamicError::MissingNativeBinding {
                                type_id: component.type_id,
                            }),
                        )?;
                        if !native_persistable(definition, Some(registry), component.type_id) {
                            return Err(PersistError::NativePersistenceUnsupported {
                                type_id: component.type_id,
                            });
                        }
                        if component.version != definition.version {
                            return Err(PersistError::ComponentVersionMismatch {
                                type_id: component.type_id,
                                expected: definition.version,
                                actual: component.version,
                            });
                        }
                        let mut defined: BTreeMap<FieldId, &crate::definition::FieldDefinition> =
                            definition
                                .fields
                                .values()
                                .map(|field| (field.id, field))
                                .collect();
                        let mut values = NativeFields::new();
                        for field in &component.fields {
                            let Some(definition_field) = defined.remove(&field.field_id) else {
                                return Err(PersistError::UnknownField {
                                    type_id: component.type_id,
                                    field: field.field_id,
                                });
                            };
                            let value = match (definition_field.value_type, &field.value) {
                                (ValueType::I32, SnapshotFieldValue::I32(value)) => {
                                    FieldValue::I32(*value)
                                }
                                (ValueType::Bool, SnapshotFieldValue::Bool(value)) => {
                                    FieldValue::Bool(*value)
                                }
                                _ => {
                                    return Err(PersistError::FieldTypeMismatch {
                                        type_id: component.type_id,
                                        field: field.field_id,
                                    });
                                }
                            };
                            values.insert(field.field_id, value);
                        }
                        if let Some((&field_id, _)) = defined.iter().next() {
                            return Err(PersistError::MissingField {
                                type_id: component.type_id,
                                field: field_id,
                            });
                        }
                        let insert: NativeConstruct =
                            registry.construct_component(component.type_id, &values);
                        let insert = insert
                            .ok_or(PersistError::NativePersistenceUnsupported {
                                type_id: component.type_id,
                            })?
                            .map_err(|message| PersistError::NativeRestoreFailed {
                                type_id: component.type_id,
                                message,
                            })?;
                        prepared_components.push(PreparedComponent::Native(insert));
                    }
                    StoragePlan::Dynamic(layout) => {
                        if !definition.persist {
                            return Err(PersistError::NonPersistentDynamicState {
                                type_id: component.type_id,
                            });
                        }
                        if component.version != definition.version {
                            return Err(PersistError::ComponentVersionMismatch {
                                type_id: component.type_id,
                                expected: definition.version,
                                actual: component.version,
                            });
                        }

                        let mut values = BTreeMap::new();
                        for field in &component.fields {
                            let Some(plan) = layout.fields.get(&field.field_id) else {
                                return Err(PersistError::UnknownField {
                                    type_id: component.type_id,
                                    field: field.field_id,
                                });
                            };
                            let value = match (plan.encoding, &field.value) {
                                (FieldEncoding::I32 { .. }, SnapshotFieldValue::I32(value)) => {
                                    FieldValue::I32(*value)
                                }
                                (FieldEncoding::Bool { .. }, SnapshotFieldValue::Bool(value)) => {
                                    FieldValue::Bool(*value)
                                }
                                _ => {
                                    return Err(PersistError::FieldTypeMismatch {
                                        type_id: component.type_id,
                                        field: field.field_id,
                                    });
                                }
                            };
                            layout::validate_field(plan, component.type_id, field.field_id, value)
                                .map_err(|error| {
                                    field_error(component.type_id, field.field_id, error)
                                })?;
                            values.insert(field.field_id, value);
                        }
                        for &field_id in layout.fields.keys() {
                            if !values.contains_key(&field_id) {
                                return Err(PersistError::MissingField {
                                    type_id: component.type_id,
                                    field: field_id,
                                });
                            }
                        }

                        let mut bytes = layout.defaults.clone();
                        for (&field_id, plan) in &layout.fields {
                            let value =
                                *values.get(&field_id).ok_or(PersistError::MissingField {
                                    type_id: component.type_id,
                                    field: field_id,
                                })?;
                            layout::encode_field(
                                plan,
                                component.type_id,
                                field_id,
                                value,
                                &mut bytes,
                            )
                            .map_err(|error| field_error(component.type_id, field_id, error))?;
                        }
                        prepared_components.push(PreparedComponent::Dynamic {
                            local: binding.local,
                            bytes,
                        });
                    }
                }
            }
            prepared.push(PreparedEntity {
                id: entity.id,
                components: prepared_components,
            });
        }

        // 全部校验通过后才修改候选 World。先预分配全部空壳并按本地 Entity
        // 升序排序，再依次分配给约定次序的主体，复用空闲槽位时也保持相对次序。
        let mut shells: Vec<Entity> = Vec::with_capacity(prepared.len());
        for _ in 0..prepared.len() {
            shells.push(world.spawn_empty().id());
        }
        shells.sort();
        for (entity, prepared_entity) in shells.into_iter().zip(prepared) {
            if !self
                .schema
                .identity
                .insert_identity(world, entity, prepared_entity.id)
            {
                world.despawn(entity);
                return Err(PersistError::AdapterRejected);
            }
            for component in prepared_entity.components {
                match component {
                    PreparedComponent::Dynamic { local, bytes } => {
                        if !local.insert_bytes(world, entity, bytes) {
                            world.despawn(entity);
                            return Err(PersistError::AdapterRejected);
                        }
                    }
                    PreparedComponent::Native(insert) => insert(world, entity),
                }
            }
        }

        if world.get_resource::<StableIdAllocator>().is_none() {
            world.init_resource::<StableIdAllocator>();
        }
        world
            .get_resource_mut::<StableIdAllocator>()
            .ok_or(PersistError::AdapterRejected)?
            .restore(snapshot.next_entity_id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{compile, DeclarationFile, FrozenDefinition, HostAuthorization};
    use crate::snapshot::MAX_DEFINITION_BYTES;
    use bevy::ecs::entity::Entity;
    use bevy::prelude::{App, Event, MinimalPlugins, On, Resource};

    #[derive(Resource)]
    struct TestResource(u32);

    #[derive(Event)]
    struct ObserverProbe;

    const ENGINE_IDENTITY: &str =
        include_str!("../../tests/fixtures/incubator/engine/data/identity.jsonc");
    const LAB_COMPONENTS: &str =
        include_str!("../../tests/fixtures/incubator/lab/data/components.jsonc");
    const LAB_PROTOTYPES: &str =
        include_str!("../../tests/fixtures/incubator/lab/data/prototypes.jsonc");

    const THERMAL: StableTypeId = StableTypeId::new(7001);
    const HEATER: StableTypeId = StableTypeId::new(7002);

    fn fixture_with_components(components: &str) -> FrozenDefinition {
        compile(
            &[
                DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
                DeclarationFile::new("lab", "data/components.jsonc", components),
                DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
            ],
            &HostAuthorization::with_stable_entity_id(),
        )
        .expect("共享温控夹具必须编译成功")
    }

    fn fixture() -> FrozenDefinition {
        fixture_with_components(LAB_COMPONENTS)
    }

    fn f(raw: u32) -> FieldId {
        FieldId::new(raw)
    }

    fn snapshot_of(mut entities: Vec<EntitySnapshot>) -> GlobalSnapshot {
        entities.sort_by_key(|entity| entity.id.0);
        let next = entities.last().map_or(1, |entity| entity.id.0 + 1);
        GlobalSnapshot {
            tick: 0,
            fixed_hz: 60,
            next_entity_id: next,
            definition: b"incubator-sim-def".to_vec(),
            modules: Vec::new(),
            entities,
            rule_timers: Vec::new(),
            entered: Vec::new(),
        }
    }

    fn entity_with_id(world: &World, id: StableEntityId) -> Entity {
        world
            .iter_entities()
            .find_map(|entity| (entity.get::<StableEntityId>() == Some(&id)).then_some(entity.id()))
            .expect("恢复后的稳定身份必须存在")
    }

    fn ordinary_entity_count(world: &World) -> usize {
        world
            .iter_entities()
            .filter(|entity| !entity.contains::<IsResource>())
            .count()
    }

    #[test]
    fn capture_and_restore_across_reverse_registered_worlds() {
        let definition = fixture();
        let mut source = World::new();
        let source_binding = DynamicWorld::bind(&mut source, &definition).unwrap();
        let (first, first_id) = source_binding
            .spawn_from_prototype(&mut source, "lab:incubator")
            .unwrap();
        let (second, second_id) = source_binding
            .spawn_from_prototype(&mut source, "lab:incubator")
            .unwrap();
        source_binding
            .write_field(&mut source, first, THERMAL, f(1), FieldValue::I32(1234))
            .unwrap();
        source_binding
            .write_field(&mut source, second, HEATER, f(2), FieldValue::I32(777))
            .unwrap();

        let captured = source_binding.capture_entities(&source).unwrap();
        assert_eq!(
            captured.iter().map(|entity| entity.id).collect::<Vec<_>>(),
            vec![first_id, second_id]
        );
        assert!(captured[0]
            .components
            .windows(2)
            .all(|pair| pair[0].type_id < pair[1].type_id));
        assert!(captured[0].components.iter().all(|component| {
            component
                .fields
                .windows(2)
                .all(|pair| pair[0].field_id < pair[1].field_id)
        }));

        let snapshot = snapshot_of(captured.clone());
        let mut target = World::new();
        let target_binding = DynamicWorld::bind_with_order(&mut target, &definition, true).unwrap();
        target_binding
            .restore_entities(&mut target, &snapshot)
            .unwrap();

        assert_eq!(target_binding.capture_entities(&target).unwrap(), captured);
        let restored_first = entity_with_id(&target, first_id);
        let restored_second = entity_with_id(&target, second_id);
        assert_eq!(
            target_binding.read_field(&target, restored_first, THERMAL, f(1)),
            Ok(DynamicValue::I32(1234))
        );
        assert_eq!(
            target_binding.read_field(&target, restored_second, HEATER, f(2)),
            Ok(DynamicValue::I32(777))
        );
        assert_eq!(
            target.resource::<StableIdAllocator>().next_id(),
            snapshot.next_entity_id
        );
        assert_eq!(snapshot.next_entity_id, 3);
    }

    #[test]
    fn removed_component_stays_absent_and_presence_round_trips() {
        let definition = fixture();
        let mut source = World::new();
        let source_binding = DynamicWorld::bind(&mut source, &definition).unwrap();
        let (entity, id) = source_binding
            .spawn_from_prototype(&mut source, "lab:incubator")
            .unwrap();
        source_binding
            .remove_component(&mut source, entity, THERMAL)
            .unwrap();
        source_binding
            .write_field(&mut source, entity, HEATER, f(2), FieldValue::I32(400))
            .unwrap();

        let captured = source_binding.capture_entities(&source).unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].components.len(), 1);
        assert_eq!(captured[0].components[0].type_id, HEATER);

        let snapshot = snapshot_of(captured);
        let mut target = World::new();
        let target_binding = DynamicWorld::bind_with_order(&mut target, &definition, true).unwrap();
        target_binding
            .restore_entities(&mut target, &snapshot)
            .unwrap();
        let restored = entity_with_id(&target, id);
        assert!(target_binding
            .has_component(&target, restored, HEATER)
            .unwrap());
        assert!(!target_binding
            .has_component(&target, restored, THERMAL)
            .unwrap());
        assert_eq!(
            target_binding.read_field(&target, restored, HEATER, f(2)),
            Ok(DynamicValue::I32(400))
        );
        assert!(target_binding
            .add_component(&mut target, restored, THERMAL)
            .unwrap());
        assert_eq!(
            target_binding.read_field(&target, restored, THERMAL, f(1)),
            Ok(DynamicValue::I32(20000))
        );
    }

    #[test]
    fn capture_rejects_missing_zero_duplicate_identity_and_non_persistent_state() {
        let definition = fixture();

        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, &definition).unwrap();
        world.spawn(StableEntityId(0));
        assert_eq!(
            binding.capture_entities(&world),
            Err(PersistError::InvalidStableEntityId(StableEntityId(0)))
        );

        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, &definition).unwrap();
        world.spawn(StableEntityId(5));
        world.spawn(StableEntityId(5));
        assert_eq!(
            binding.capture_entities(&world),
            Err(PersistError::DuplicateStableEntityId(StableEntityId(5)))
        );

        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, &definition).unwrap();
        let entity = world.spawn_empty().id();
        binding.add_component(&mut world, entity, THERMAL).unwrap();
        assert_eq!(
            binding.capture_entities(&world),
            Err(PersistError::MissingStableEntityId { component: THERMAL })
        );

        let non_persistent = fixture_with_components(&LAB_COMPONENTS.replacen(
            "\"persist\": true",
            "\"persist\": false",
            1,
        ));
        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, &non_persistent).unwrap();
        binding
            .spawn_from_prototype(&mut world, "lab:incubator")
            .unwrap();
        assert_eq!(
            binding.capture_entities(&world),
            Err(PersistError::NonPersistentDynamicState { type_id: THERMAL })
        );
    }

    #[test]
    fn restore_validates_fully_and_leaves_world_untouched_on_errors() {
        let definition = fixture();
        let mut source = World::new();
        let source_binding = DynamicWorld::bind(&mut source, &definition).unwrap();
        source_binding
            .spawn_from_prototype(&mut source, "lab:incubator")
            .unwrap();
        let base = snapshot_of(source_binding.capture_entities(&source).unwrap());

        let mut target = World::new();
        let target_binding = DynamicWorld::bind_with_order(&mut target, &definition, true).unwrap();
        let assert_rejected =
            |world: &mut World, snapshot: &GlobalSnapshot, expected: PersistError| {
                let before = snapshot.clone();
                let error = target_binding
                    .restore_entities(world, snapshot)
                    .unwrap_err();
                assert_eq!(error, expected);
                assert_eq!(*snapshot, before, "失败不得修改原快照");
                assert_eq!(ordinary_entity_count(world), 0, "失败不得写入普通实体");
                assert!(world.get_resource::<StableIdAllocator>().is_none());
            };

        let mut unknown = base.clone();
        unknown.entities[0].components.push(ComponentSnapshot {
            type_id: StableTypeId::new(9999),
            version: 1,
            fields: Vec::new(),
        });
        assert_rejected(
            &mut target,
            &unknown,
            PersistError::UnknownComponent {
                type_id: StableTypeId::new(9999),
            },
        );

        let mut version = base.clone();
        version.entities[0].components[0].version = 2;
        assert_rejected(
            &mut target,
            &version,
            PersistError::ComponentVersionMismatch {
                type_id: THERMAL,
                expected: 1,
                actual: 2,
            },
        );

        let mut missing = base.clone();
        missing.entities[0].components[0]
            .fields
            .retain(|field| field.field_id != f(2));
        assert_rejected(
            &mut target,
            &missing,
            PersistError::MissingField {
                type_id: THERMAL,
                field: f(2),
            },
        );

        let mut unknown_field = base.clone();
        unknown_field.entities[0].components[0]
            .fields
            .push(FieldSnapshot {
                field_id: f(99),
                value: SnapshotFieldValue::I32(1),
            });
        assert_rejected(
            &mut target,
            &unknown_field,
            PersistError::UnknownField {
                type_id: THERMAL,
                field: f(99),
            },
        );

        let mut wrong_type = base.clone();
        wrong_type.entities[0].components[0].fields[0].value = SnapshotFieldValue::Bool(true);
        assert_rejected(
            &mut target,
            &wrong_type,
            PersistError::FieldTypeMismatch {
                type_id: THERMAL,
                field: f(1),
            },
        );

        let mut out_of_range = base.clone();
        out_of_range.entities[0].components[1].fields[1].value = SnapshotFieldValue::I32(0);
        assert_rejected(
            &mut target,
            &out_of_range,
            PersistError::FieldOutOfRange {
                type_id: HEATER,
                field: f(2),
                value: 0,
                min: Some(1),
                max: None,
            },
        );

        let mut over_budget = base.clone();
        over_budget.definition = vec![0; MAX_DEFINITION_BYTES + 1];
        let before = over_budget.clone();
        assert!(matches!(
            target_binding.restore_entities(&mut target, &over_budget),
            Err(PersistError::Snapshot(SnapshotError::OverBudget(
                "definition"
            )))
        ));
        assert_eq!(over_budget, before);
        assert_eq!(ordinary_entity_count(&target), 0);

        let mut duplicate = base.clone();
        duplicate.entities.push(duplicate.entities[0].clone());
        assert!(matches!(
            target_binding.restore_entities(&mut target, &duplicate),
            Err(PersistError::Snapshot(SnapshotError::Invalid(_)))
        ));
        let mut zero = base.clone();
        zero.entities[0].id = StableEntityId(0);
        assert!(matches!(
            target_binding.restore_entities(&mut target, &zero),
            Err(PersistError::Snapshot(SnapshotError::Invalid(_)))
        ));
        assert_eq!(ordinary_entity_count(&target), 0);

        target_binding.restore_entities(&mut target, &base).unwrap();
        assert_eq!(
            target_binding.capture_entities(&target).unwrap(),
            base.entities
        );
        assert_eq!(
            target.resource::<StableIdAllocator>().next_id(),
            base.next_entity_id
        );

        let mut nonempty = World::new();
        let nonempty_binding = DynamicWorld::bind(&mut nonempty, &definition).unwrap();
        nonempty.spawn(StableEntityId(99));
        assert_eq!(
            nonempty_binding.restore_entities(&mut nonempty, &base),
            Err(PersistError::WorldNotEmpty)
        );
        assert_eq!(ordinary_entity_count(&nonempty), 1);
        assert!(nonempty.iter_entities().count() > 1);
    }

    #[test]
    fn restore_accepts_new_app_world_with_minimal_plugins_and_resources() {
        let definition = fixture();
        let mut source = World::new();
        let source_binding = DynamicWorld::bind(&mut source, &definition).unwrap();
        let (entity, _) = source_binding
            .spawn_from_prototype(&mut source, "lab:incubator")
            .unwrap();
        source_binding
            .write_field(&mut source, entity, THERMAL, f(1), FieldValue::I32(2222))
            .unwrap();
        let captured = source_binding.capture_entities(&source).unwrap();
        let snapshot = snapshot_of(captured.clone());

        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(TestResource(7));
        let binding = DynamicWorld::bind(app.world_mut(), &definition).unwrap();
        assert_eq!(ordinary_entity_count(app.world()), 0);
        assert!(app
            .world()
            .iter_entities()
            .any(|entity| entity.contains::<IsResource>()));

        binding
            .restore_entities(app.world_mut(), &snapshot)
            .unwrap();
        assert_eq!(ordinary_entity_count(app.world()), captured.len());
        assert_eq!(binding.capture_entities(app.world()).unwrap(), captured);
        assert_eq!(
            app.world().resource::<StableIdAllocator>().next_id(),
            snapshot.next_entity_id
        );
        assert_eq!(
            app.world().resource::<TestResource>().0,
            7,
            "资源实体不能被误当作普通实体或破坏"
        );
    }

    fn snapshot_with_three_entities() -> (FrozenDefinition, GlobalSnapshot, Vec<EntitySnapshot>) {
        let definition = fixture();
        let mut source = World::new();
        let source_binding = DynamicWorld::bind(&mut source, &definition).unwrap();
        for _ in 0..3 {
            let (entity, id) = source_binding
                .spawn_from_prototype(&mut source, "lab:incubator")
                .unwrap();
            source_binding
                .write_field(
                    &mut source,
                    entity,
                    THERMAL,
                    f(1),
                    FieldValue::I32(id.0 as i32 * 100),
                )
                .unwrap();
        }
        let captured = source_binding.capture_entities(&source).unwrap();
        let snapshot = snapshot_of(captured.clone());
        (definition, snapshot, captured)
    }

    fn assert_local_entity_order(world: &World, expected: &[StableEntityId]) {
        let entities: Vec<Entity> = expected
            .iter()
            .map(|&id| entity_with_id(world, id))
            .collect();
        assert!(
            entities.windows(2).all(|pair| pair[0] < pair[1]),
            "本地 Entity 次序应为 {expected:?}，实际 {entities:?}"
        );
    }

    #[test]
    fn ordered_restore_reverses_and_partially_orders_without_mutating_snapshot() {
        let (definition, snapshot, captured) = snapshot_with_three_entities();
        let before = snapshot.clone();
        let ids: Vec<StableEntityId> = snapshot.entities.iter().map(|entity| entity.id).collect();
        assert_eq!(
            ids,
            vec![StableEntityId(1), StableEntityId(2), StableEntityId(3)]
        );

        let mut target = World::new();
        let binding = DynamicWorld::bind_with_order(&mut target, &definition, true).unwrap();
        binding
            .restore_entities_ordered(&mut target, &snapshot, &[ids[2], ids[1], ids[0]])
            .unwrap();
        assert_local_entity_order(&target, &[ids[2], ids[1], ids[0]]);
        assert_eq!(binding.capture_entities(&target).unwrap(), captured);
        assert_eq!(snapshot, before, "有序恢复不得改写快照或其规范排序");
        assert!(snapshot
            .entities
            .windows(2)
            .all(|pair| pair[0].id.0 < pair[1].id.0));

        let mut partial = World::new();
        let binding = DynamicWorld::bind_with_order(&mut partial, &definition, true).unwrap();
        binding
            .restore_entities_ordered(&mut partial, &snapshot, &[ids[1]])
            .unwrap();
        assert_local_entity_order(&partial, &[ids[1], ids[0], ids[2]]);
        assert_eq!(binding.capture_entities(&partial).unwrap(), captured);
        assert_eq!(snapshot, before);
    }

    #[test]
    fn ordered_restore_rejects_bad_ordered_references_before_writing() {
        let (definition, snapshot, _) = snapshot_with_three_entities();
        let before = snapshot.clone();
        let ids: Vec<StableEntityId> = snapshot.entities.iter().map(|entity| entity.id).collect();
        let mut target = World::new();
        let binding = DynamicWorld::bind_with_order(&mut target, &definition, true).unwrap();

        for bad in [
            vec![StableEntityId(0)],
            vec![ids[0], ids[0]],
            vec![StableEntityId(99)],
        ] {
            let error = binding
                .restore_entities_ordered(&mut target, &snapshot, &bad)
                .unwrap_err();
            assert!(matches!(
                error,
                PersistError::Snapshot(SnapshotError::Invalid(_))
            ));
            assert_eq!(snapshot, before, "失败不得修改快照");
            assert_eq!(ordinary_entity_count(&target), 0, "失败不得写入普通实体");
            assert!(target.get_resource::<StableIdAllocator>().is_none());
        }
        binding
            .restore_entities_ordered(&mut target, &snapshot, &[])
            .unwrap();
        assert_eq!(
            binding.capture_entities(&target).unwrap(),
            snapshot.entities
        );
    }

    #[test]
    fn ordered_restore_reuses_entity_slots_after_local_entity_sort() {
        let (definition, snapshot, captured) = snapshot_with_three_entities();
        let before = snapshot.clone();
        let ids: Vec<StableEntityId> = snapshot.entities.iter().map(|entity| entity.id).collect();
        let mut target = World::new();
        let binding = DynamicWorld::bind_with_order(&mut target, &definition, true).unwrap();

        let mut temporary: Vec<Entity> = Vec::new();
        // Bevy 0.19 按 128 个一批释放本地缓存，需跨过批次才能实际复用。
        for _ in 0..256 {
            temporary.push(target.spawn_empty().id());
        }
        let mut freed_indices: Vec<u32> =
            temporary.iter().map(|entity| entity.index_u32()).collect();
        freed_indices.sort_unstable();
        temporary.sort();
        for entity in temporary {
            target.despawn(entity);
        }

        // 只约束 Entity 相对次序，不假定分配器按 index 递增返回。
        binding
            .restore_entities_ordered(&mut target, &snapshot, &[ids[2], ids[0]])
            .unwrap();
        let desired = [ids[2], ids[0], ids[1]];
        assert_local_entity_order(&target, &desired);
        let restored_indices: Vec<u32> = desired
            .iter()
            .map(|&id| entity_with_id(&target, id).index_u32())
            .collect();
        assert!(
            restored_indices
                .iter()
                .all(|index| freed_indices.binary_search(index).is_ok()),
            "应复用释放的实体槽位"
        );
        assert_eq!(binding.capture_entities(&target).unwrap(), captured);
        assert_eq!(snapshot, before);
        assert!(snapshot
            .entities
            .windows(2)
            .all(|pair| pair[0].id.0 < pair[1].id.0));
    }

    #[test]
    fn restore_allows_bevy_observer_infrastructure_but_rejects_sim_state_on_it() {
        let definition = fixture();
        let mut source = World::new();
        let source_binding = DynamicWorld::bind(&mut source, &definition).unwrap();
        source_binding
            .spawn_from_prototype(&mut source, "lab:incubator")
            .unwrap();
        let snapshot = snapshot_of(source_binding.capture_entities(&source).unwrap());

        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, &definition).unwrap();
        let observer = world.add_observer(|_: On<ObserverProbe>| {}).id();
        assert!(world
            .get::<bevy::ecs::observer::Observer>(observer)
            .is_some());
        binding.restore_entities(&mut world, &snapshot).unwrap();
        assert_eq!(binding.capture_entities(&world).unwrap(), snapshot.entities);

        let mut with_stable = World::new();
        let binding = DynamicWorld::bind(&mut with_stable, &definition).unwrap();
        let observer = with_stable.add_observer(|_: On<ObserverProbe>| {}).id();
        with_stable.entity_mut(observer).insert(StableEntityId(9));
        assert_eq!(
            binding.restore_entities(&mut with_stable, &snapshot),
            Err(PersistError::ResourceEntityHasStableId(StableEntityId(9)))
        );

        let mut with_logic = World::new();
        let binding = DynamicWorld::bind(&mut with_logic, &definition).unwrap();
        let observer = with_logic.add_observer(|_: On<ObserverProbe>| {}).id();
        binding
            .add_component(&mut with_logic, observer, THERMAL)
            .unwrap();
        assert_eq!(
            binding.restore_entities(&mut with_logic, &snapshot),
            Err(PersistError::ResourceEntityHasDynamicState { type_id: THERMAL })
        );
    }

    #[test]
    fn resource_entities_with_simulation_state_are_rejected() {
        let definition = fixture();
        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, &definition).unwrap();
        let empty_snapshot = snapshot_of(Vec::new());
        assert!(binding.capture_entities(&world).unwrap().is_empty());
        assert!(binding
            .restore_entities(&mut world, &empty_snapshot)
            .is_ok());

        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, &definition).unwrap();
        let resource_entity = world
            .resource_entities()
            .iter()
            .map(|(_, entity)| entity)
            .next()
            .expect("ActiveBinding 资源实体必须存在");
        world.entity_mut(resource_entity).insert(StableEntityId(9));
        assert_eq!(
            binding.capture_entities(&world),
            Err(PersistError::ResourceEntityHasStableId(StableEntityId(9)))
        );
        let empty_snapshot = snapshot_of(Vec::new());
        assert_eq!(
            binding.restore_entities(&mut world, &empty_snapshot),
            Err(PersistError::ResourceEntityHasStableId(StableEntityId(9)))
        );

        world.entity_mut(resource_entity).remove::<StableEntityId>();
        binding
            .add_component(&mut world, resource_entity, THERMAL)
            .unwrap();
        assert_eq!(
            binding.capture_entities(&world),
            Err(PersistError::ResourceEntityHasDynamicState { type_id: THERMAL })
        );
        assert_eq!(
            binding.restore_entities(&mut world, &empty_snapshot),
            Err(PersistError::ResourceEntityHasDynamicState { type_id: THERMAL })
        );
    }
}
