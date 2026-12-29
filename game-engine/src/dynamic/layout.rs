//! 纯安全的动态组件布局规划与字段编解码。
//!
//! 默认布局按 `FieldId` 升序排列，可选紧凑布局按字段对齐降序重排（同对齐仍按
//! `FieldId` 升序），两者都按对齐 1 紧凑排列、不插入填充字节：
//! - `i32`：4 字节小端，对齐 4；
//! - `bool`：1 字节，`0` / `1`，对齐 1；
//! - `StableEntityId`：只允许出现在原生身份绑定上，不占用动态字节。
//!
//! 重排只改变动态字段偏移与物理描述符名，不改变字段集合、默认值、逻辑定义或身份；
//! 大小仍严格等于各字段字节数之和，以满足私有适配器对齐 1 的 `Layout` 约束。
//! 本文件不接触 `World`、`ComponentId` 或原始指针。

use std::alloc::Layout;
use std::collections::BTreeMap;

use crate::definition::{
    Access, ComponentDefinition, FieldId, FieldValue, ValueType, ENGINE_IDENTITY,
    ENGINE_IDENTITY_TYPE_ID, STABLE_ENTITY_ID_BINDING,
};

use super::{DynamicError, DynamicLayoutMode, DynamicValue};

const I32_SIZE: usize = 4;
const BOOL_SIZE: usize = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FieldEncoding {
    I32 { offset: usize },
    Bool { offset: usize },
    StableEntityId,
    Native { value_type: ValueType },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FieldPlan {
    pub encoding: FieldEncoding,
    pub default: Option<FieldValue>,
    pub min: Option<i32>,
    pub max: Option<i32>,
}

impl FieldPlan {
    fn validate_value(
        &self,
        type_id: crate::ids::StableTypeId,
        field_id: FieldId,
        value: FieldValue,
    ) -> Result<(), DynamicError> {
        match (self.encoding, value) {
            (FieldEncoding::I32 { .. }, FieldValue::I32(v)) => {
                if self.min.is_some_and(|bound| v < bound)
                    || self.max.is_some_and(|bound| v > bound)
                {
                    Err(DynamicError::OutOfRange {
                        type_id,
                        field: field_id,
                        value: v,
                        min: self.min,
                        max: self.max,
                    })
                } else {
                    Ok(())
                }
            }
            (FieldEncoding::Bool { .. }, FieldValue::Bool(_)) => Ok(()),
            (FieldEncoding::StableEntityId | FieldEncoding::Native { .. }, _) => {
                Err(DynamicError::ReadOnly {
                    type_id,
                    field: Some(field_id),
                })
            }
            (FieldEncoding::I32 { .. } | FieldEncoding::Bool { .. }, _) => {
                Err(DynamicError::WrongType {
                    type_id,
                    field: field_id,
                })
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DynamicLayout {
    pub size: usize,
    pub fields: BTreeMap<FieldId, FieldPlan>,
    pub defaults: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum StoragePlan {
    Dynamic(DynamicLayout),
    NativeIdentity {
        fields: BTreeMap<FieldId, FieldPlan>,
    },
    Native {
        fields: BTreeMap<FieldId, FieldPlan>,
    },
}

impl StoragePlan {
    pub(super) fn fields(&self) -> &BTreeMap<FieldId, FieldPlan> {
        match self {
            Self::Dynamic(layout) => &layout.fields,
            Self::NativeIdentity { fields } | Self::Native { fields } => fields,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ComponentPlan {
    pub access: Access,
    pub storage: StoragePlan,
    pub descriptor_name: Option<String>,
}

/// 规划宿主授权的只读原生组件（字段由 typed native 访问器读取，不产生字节布局）。
pub(super) fn plan_native_component(
    component: &ComponentDefinition,
) -> Result<ComponentPlan, DynamicError> {
    let Some(binding) = &component.binding else {
        return Err(DynamicError::InvalidDefinition(format!(
            "组件 {} 缺少原生绑定",
            component.id
        )));
    };
    if binding.name == STABLE_ENTITY_ID_BINDING || component.type_id == ENGINE_IDENTITY_TYPE_ID {
        return Err(DynamicError::InvalidDefinition(format!(
            "组件 {} 是隐式稳定身份，不能按普通原生组件规划",
            component.id
        )));
    }
    if component.access != Access::ReadOnly {
        return Err(DynamicError::InvalidDefinition(format!(
            "原生组件 {} 必须为只读",
            component.id
        )));
    }
    if component.fields.is_empty() {
        return Err(DynamicError::InvalidDefinition(format!(
            "原生组件 {} 没有导出字段",
            component.id
        )));
    }
    let mut fields = BTreeMap::new();
    for field in component.fields.values() {
        if field.id.get() == 0 {
            return Err(DynamicError::InvalidDefinition(format!(
                "原生组件 {} 字段 {} 使用保留字段 ID 0",
                component.id, field.name
            )));
        }
        if !matches!(field.value_type, ValueType::I32 | ValueType::Bool)
            || field.default.is_some()
            || field.min.is_some()
            || field.max.is_some()
            || field.unit.is_some()
        {
            return Err(DynamicError::InvalidDefinition(format!(
                "原生字段 {}.{} 形态非法",
                component.id, field.name
            )));
        }
        let plan = FieldPlan {
            encoding: FieldEncoding::Native {
                value_type: field.value_type,
            },
            default: None,
            min: None,
            max: None,
        };
        if fields.insert(field.id, plan).is_some() {
            return Err(DynamicError::InvalidDefinition(format!(
                "原生组件 {} 存在重复字段 ID {}",
                component.id,
                field.id.get()
            )));
        }
    }
    Ok(ComponentPlan {
        access: component.access,
        storage: StoragePlan::Native { fields },
        descriptor_name: None,
    })
}

fn field_alignment(value_type: ValueType) -> usize {
    match value_type {
        ValueType::I32 => I32_SIZE,
        ValueType::Bool => BOOL_SIZE,
        ValueType::StableEntityId => 0,
    }
}

/// 规划一个冻结组件定义；所有不支持的形态都在这里拒绝。
pub(super) fn plan_component(
    component: &ComponentDefinition,
    layout_mode: DynamicLayoutMode,
) -> Result<ComponentPlan, DynamicError> {
    if !component.type_id.is_valid() {
        return Err(DynamicError::InvalidDefinition(format!(
            "组件 {} 使用保留类型 ID 0",
            component.id
        )));
    }

    if let Some(binding) = &component.binding {
        if binding.name != STABLE_ENTITY_ID_BINDING
            || component.id != ENGINE_IDENTITY
            || component.type_id != ENGINE_IDENTITY_TYPE_ID
        {
            return Err(DynamicError::InvalidDefinition(format!(
                "组件 {} 使用了不支持的原生绑定 {}",
                component.id, binding.name
            )));
        }
        if component.access != Access::ReadOnly {
            return Err(DynamicError::InvalidDefinition(format!(
                "原生身份组件 {} 必须为只读",
                component.id
            )));
        }
        if component.fields.is_empty() {
            return Err(DynamicError::InvalidDefinition(format!(
                "原生身份组件 {} 没有导出字段",
                component.id
            )));
        }
        let mut fields = BTreeMap::new();
        for field in component.fields.values() {
            if field.id.get() == 0 || field.value_type != ValueType::StableEntityId {
                return Err(DynamicError::InvalidDefinition(format!(
                    "原生身份字段 {}.{} 类型或 ID 非法",
                    component.id, field.name
                )));
            }
            if field.default.is_some() || field.min.is_some() || field.max.is_some() {
                return Err(DynamicError::InvalidDefinition(format!(
                    "原生身份字段 {}.{} 不允许默认值或范围",
                    component.id, field.name
                )));
            }
            let plan = FieldPlan {
                encoding: FieldEncoding::StableEntityId,
                default: None,
                min: None,
                max: None,
            };
            if fields.insert(field.id, plan).is_some() {
                return Err(DynamicError::InvalidDefinition(format!(
                    "组件 {} 存在重复字段 ID {}",
                    component.id,
                    field.id.get()
                )));
            }
        }
        return Ok(ComponentPlan {
            access: component.access,
            storage: StoragePlan::NativeIdentity { fields },
            descriptor_name: None,
        });
    }

    if component.fields.is_empty() {
        return Err(DynamicError::InvalidDefinition(format!(
            "动态组件 {} 没有字段",
            component.id
        )));
    }

    let mut ordered: Vec<_> = component.fields.values().collect();
    match layout_mode {
        DynamicLayoutMode::FieldIdOrder => ordered.sort_by_key(|field| field.id),
        DynamicLayoutMode::AlignedCompact => ordered.sort_by_key(|field| {
            (
                std::cmp::Reverse(field_alignment(field.value_type)),
                field.id,
            )
        }),
    }

    let mut fields = BTreeMap::new();
    let mut size = 0usize;
    let mut key_parts = Vec::with_capacity(ordered.len());
    for field in ordered {
        if field.id.get() == 0 {
            return Err(DynamicError::InvalidDefinition(format!(
                "组件 {} 的字段 {} 使用保留字段 ID 0",
                component.id, field.name
            )));
        }
        if fields.contains_key(&field.id) {
            return Err(DynamicError::InvalidDefinition(format!(
                "组件 {} 存在重复字段 ID {}",
                component.id,
                field.id.get()
            )));
        }
        let (encoding, key) = match field.value_type {
            ValueType::I32 => {
                let offset = size;
                size = size.checked_add(I32_SIZE).ok_or_else(|| {
                    DynamicError::InvalidDefinition(format!("组件 {} 布局过大", component.id))
                })?;
                (
                    FieldEncoding::I32 { offset },
                    format!("i32@{}", field.id.get()),
                )
            }
            ValueType::Bool => {
                let offset = size;
                size = size.checked_add(BOOL_SIZE).ok_or_else(|| {
                    DynamicError::InvalidDefinition(format!("组件 {} 布局过大", component.id))
                })?;
                (
                    FieldEncoding::Bool { offset },
                    format!("bool@{}", field.id.get()),
                )
            }
            ValueType::StableEntityId => {
                return Err(DynamicError::InvalidDefinition(format!(
                    "动态字段 {}.{} 不能使用 StableEntityId",
                    component.id, field.name
                )));
            }
        };
        let plan = FieldPlan {
            encoding,
            default: field.default,
            min: field.min,
            max: field.max,
        };
        validate_default(component, field, &plan)?;
        fields.insert(field.id, plan);
        key_parts.push(key);
    }

    if size == 0 || Layout::from_size_align(size, 1).is_err() {
        return Err(DynamicError::InvalidDefinition(format!(
            "组件 {} 布局大小非法",
            component.id
        )));
    }

    let mut defaults = vec![0u8; size];
    for (field_id, plan) in &fields {
        let default = plan.default.ok_or_else(|| {
            DynamicError::InvalidDefinition(format!(
                "组件 {} 字段 {} 缺少默认值",
                component.id,
                field_id.get()
            ))
        })?;
        match (plan.encoding, default) {
            (FieldEncoding::I32 { offset }, FieldValue::I32(v)) => {
                defaults[offset..offset + I32_SIZE].copy_from_slice(&v.to_le_bytes());
            }
            (FieldEncoding::Bool { offset }, FieldValue::Bool(v)) => {
                defaults[offset] = u8::from(v);
            }
            _ => {
                return Err(DynamicError::InvalidDefinition(format!(
                    "组件 {} 字段 {} 默认值类型不匹配",
                    component.id,
                    field_id.get()
                )));
            }
        }
    }

    let layout_key = key_parts.join(",");
    let descriptor_name = match layout_mode {
        DynamicLayoutMode::FieldIdOrder => format!(
            "game_engine.dynamic:{}:{}:v{}:{}",
            component.id,
            component.type_id.get(),
            component.version,
            layout_key
        ),
        DynamicLayoutMode::AlignedCompact => format!(
            "game_engine.dynamic:{}:{}:v{}:aligned:{}",
            component.id,
            component.type_id.get(),
            component.version,
            layout_key
        ),
    };
    Ok(ComponentPlan {
        access: component.access,
        storage: StoragePlan::Dynamic(DynamicLayout {
            size,
            fields,
            defaults,
        }),
        descriptor_name: Some(descriptor_name),
    })
}

fn validate_default(
    component: &ComponentDefinition,
    field: &crate::definition::FieldDefinition,
    plan: &FieldPlan,
) -> Result<(), DynamicError> {
    let Some(default) = plan.default else {
        return Err(DynamicError::InvalidDefinition(format!(
            "组件 {} 字段 {} 缺少默认值",
            component.id, field.name
        )));
    };
    match (plan.encoding, default) {
        (FieldEncoding::I32 { .. }, FieldValue::I32(v)) => {
            if plan.min.is_some_and(|bound| v < bound) || plan.max.is_some_and(|bound| v > bound) {
                return Err(DynamicError::InvalidDefinition(format!(
                    "组件 {} 字段 {} 默认值超出范围",
                    component.id, field.name
                )));
            }
        }
        (FieldEncoding::Bool { .. }, FieldValue::Bool(_)) => {}
        _ => {
            return Err(DynamicError::InvalidDefinition(format!(
                "组件 {} 字段 {} 默认值类型不匹配",
                component.id, field.name
            )));
        }
    }
    Ok(())
}

/// 只校验字段写入的类型与范围，不修改任何字节。
pub(super) fn validate_field(
    plan: &FieldPlan,
    type_id: crate::ids::StableTypeId,
    field_id: FieldId,
    value: FieldValue,
) -> Result<(), DynamicError> {
    plan.validate_value(type_id, field_id, value)
}

/// 把字段值编码进已初始化的组件字节。
pub(super) fn encode_field(
    plan: &FieldPlan,
    type_id: crate::ids::StableTypeId,
    field_id: FieldId,
    value: FieldValue,
    bytes: &mut [u8],
) -> Result<(), DynamicError> {
    plan.validate_value(type_id, field_id, value)?;
    match (plan.encoding, value) {
        (FieldEncoding::I32 { offset }, FieldValue::I32(v)) => {
            let slot = bytes
                .get_mut(offset..offset + I32_SIZE)
                .ok_or_else(|| DynamicError::InvalidDefinition("字段偏移越界".to_string()))?;
            slot.copy_from_slice(&v.to_le_bytes());
        }
        (FieldEncoding::Bool { offset }, FieldValue::Bool(v)) => {
            let slot = bytes
                .get_mut(offset)
                .ok_or_else(|| DynamicError::InvalidDefinition("字段偏移越界".to_string()))?;
            *slot = u8::from(v);
        }
        (FieldEncoding::Native { .. }, _) => {
            return Err(DynamicError::ReadOnly {
                type_id,
                field: Some(field_id),
            });
        }
        _ => {
            return Err(DynamicError::WrongType {
                type_id,
                field: field_id,
            });
        }
    }
    Ok(())
}

/// 从完整组件字节解码一个字段。
pub(super) fn decode_field(
    plan: &FieldPlan,
    type_id: crate::ids::StableTypeId,
    field_id: FieldId,
    bytes: &[u8],
) -> Result<DynamicValue, DynamicError> {
    match plan.encoding {
        FieldEncoding::I32 { offset } => {
            let slot = bytes
                .get(offset..offset + I32_SIZE)
                .ok_or_else(|| DynamicError::InvalidDefinition("字段偏移越界".to_string()))?;
            let raw: [u8; 4] = slot
                .try_into()
                .map_err(|_| DynamicError::InvalidDefinition("字段长度错误".to_string()))?;
            Ok(DynamicValue::I32(i32::from_le_bytes(raw)))
        }
        FieldEncoding::Bool { offset } => {
            let byte = *bytes
                .get(offset)
                .ok_or_else(|| DynamicError::InvalidDefinition("字段偏移越界".to_string()))?;
            if byte > 1 {
                return Err(DynamicError::InvalidDefinition(
                    "动态 bool 字节不是 0/1".to_string(),
                ));
            }
            Ok(DynamicValue::Bool(byte == 1))
        }
        FieldEncoding::StableEntityId | FieldEncoding::Native { .. } => {
            Err(DynamicError::WrongType {
                type_id,
                field: field_id,
            })
        }
    }
}
