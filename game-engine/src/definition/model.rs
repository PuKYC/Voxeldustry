//! 冻结逻辑定义的纯数据模型：不含 `World`、`Entity` 或 `ComponentId`。

use std::collections::BTreeMap;
use std::fmt;

pub use crate::ids::StableTypeId;

/// 逻辑组件内的稳定字段 ID。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FieldId(u32);

impl FieldId {
    /// 由裸值构造。
    #[must_use]
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// 裸值。
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl fmt::Display for FieldId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 组件读写方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// 动态字段可写。
    ReadWrite,
    /// 原生只读绑定。
    ReadOnly,
}

/// 字段可见范围上限；缺省为 [`Audience::ServerOnly`]。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Audience {
    /// 仅服务端可见。
    ServerOnly,
    /// 所有者可见。
    Owner,
    /// 订阅者可见。
    Subscribers,
}

/// 逻辑字段类型；首版动态字段固定为 `i32` / `bool`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueType {
    /// 32 位有符号整数。
    I32,
    /// 布尔值。
    Bool,
    /// 宿主提供的原生稳定实体身份，只读。
    StableEntityId,
}

/// 字段默认值或原型初始化值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldValue {
    /// `i32` 值。
    I32(i32),
    /// `bool` 值。
    Bool(bool),
}

/// 原型驻留方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Residence {
    /// 全局常驻。
    Global,
}

/// 原生只读绑定描述。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeBinding {
    /// 宿主授权的原生绑定名。
    pub name: String,
}

/// 冻结后的字段定义。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldDefinition {
    pub id: FieldId,
    pub name: String,
    pub value_type: ValueType,
    pub default: Option<FieldValue>,
    pub min: Option<i32>,
    pub max: Option<i32>,
    pub unit: Option<String>,
    pub audience: Audience,
}

/// 冻结后的组件定义。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComponentDefinition {
    pub id: String,
    pub type_id: StableTypeId,
    pub version: u32,
    pub persist: bool,
    pub access: Access,
    pub binding: Option<NativeBinding>,
    pub fields: BTreeMap<String, FieldDefinition>,
}

impl ComponentDefinition {
    /// 按名字取字段。
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&FieldDefinition> {
        self.fields.get(name)
    }
}

/// 原型对单个组件的初始化选择。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrototypeComponent {
    /// 显式字段初始化；空表示全部采用组件默认值。
    pub values: BTreeMap<String, FieldValue>,
}

/// 冻结后的原型定义。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrototypeDefinition {
    pub id: String,
    pub residence: Residence,
    pub components: BTreeMap<String, PrototypeComponent>,
}

/// 不含 World ID 的冻结逻辑定义；集合按稳定名字排序。
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct FrozenDefinition {
    components: BTreeMap<String, ComponentDefinition>,
    prototypes: BTreeMap<String, PrototypeDefinition>,
}

impl FrozenDefinition {
    pub(crate) fn from_parts(
        components: BTreeMap<String, ComponentDefinition>,
        prototypes: BTreeMap<String, PrototypeDefinition>,
    ) -> Self {
        Self {
            components,
            prototypes,
        }
    }

    /// 按 ID 取组件。
    #[must_use]
    pub fn component(&self, id: &str) -> Option<&ComponentDefinition> {
        self.components.get(id)
    }

    /// 按稳定 ID 升序遍历组件。
    pub fn components(&self) -> impl Iterator<Item = &ComponentDefinition> {
        self.components.values()
    }

    /// 按 ID 取原型。
    #[must_use]
    pub fn prototype(&self, id: &str) -> Option<&PrototypeDefinition> {
        self.prototypes.get(id)
    }

    /// 按稳定 ID 升序遍历原型。
    pub fn prototypes(&self) -> impl Iterator<Item = &PrototypeDefinition> {
        self.prototypes.values()
    }
}
