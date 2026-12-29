//! 宿主授权的原生只读组件注册表与安全类型擦除访问器。
//!
//! 这里只保存宿主 Rust 侧注册的字段模式与访问函数；冻结的 `FrozenDefinition`
//! 只记录组件 ID、稳定类型号、schema 版本、绑定名和导出字段，不包含函数指针、
//! `ComponentId`、`WorldId` 或任何 `unsafe`。

use std::any::TypeId;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use bevy::ecs::component::{Component, ComponentId};
use bevy::ecs::entity::Entity;
use bevy::ecs::world::{FilteredEntityRef, World, WorldId};

use super::compiler::valid_field_name;
use super::{
    Access, Audience, ComponentDefinition, FieldDefinition, FieldId, FieldValue, FrozenDefinition,
    StableTypeId, ValueType, ENGINE_IDENTITY, STABLE_ENTITY_ID_BINDING,
};
use crate::identity::StableEntityId;
use crate::ids::IdPartition;

/// 原生只读字段支持的逻辑类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NativeFieldType {
    /// 32 位有符号整数。
    I32,
    /// 布尔值。
    Bool,
}

impl NativeFieldType {
    /// 对应冻结定义中的字段类型。
    #[must_use]
    pub const fn value_type(self) -> ValueType {
        match self {
            Self::I32 => ValueType::I32,
            Self::Bool => ValueType::Bool,
        }
    }

    fn matches(self, value: FieldValue) -> bool {
        matches!(
            (self, value),
            (Self::I32, FieldValue::I32(_)) | (Self::Bool, FieldValue::Bool(_))
        )
    }
}

/// 宿主注册的原生字段模式。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeFieldSpec {
    /// 稳定字段名（数据包 `expose` 只引用它，不能重新定义）。
    pub name: String,
    /// 组件内稳定字段 ID。
    pub id: FieldId,
    /// 字段类型，仅允许 `i32` / `bool`。
    pub field_type: NativeFieldType,
    /// 宿主授予的字段受众上限；缺省仅服务端可见。
    pub audience: Audience,
}

impl NativeFieldSpec {
    /// 构造 `i32` 原生字段。
    #[must_use]
    pub fn i32(name: impl Into<String>, id: FieldId) -> Self {
        Self {
            name: name.into(),
            id,
            field_type: NativeFieldType::I32,
            audience: Audience::ServerOnly,
        }
    }

    /// 构造 `bool` 原生字段。
    #[must_use]
    pub fn bool(name: impl Into<String>, id: FieldId) -> Self {
        Self {
            name: name.into(),
            id,
            field_type: NativeFieldType::Bool,
            audience: Audience::ServerOnly,
        }
    }

    /// 设置宿主授予的字段受众上限。
    #[must_use]
    pub fn with_audience(mut self, audience: Audience) -> Self {
        self.audience = audience;
        self
    }

    /// 转为冻结定义中的字段描述；原生字段没有默认值和范围。
    #[must_use]
    pub fn definition(&self) -> FieldDefinition {
        FieldDefinition {
            id: self.id,
            name: self.name.clone(),
            value_type: self.field_type.value_type(),
            default: None,
            min: None,
            max: None,
            unit: None,
            audience: self.audience,
        }
    }
}

/// 宿主注册的具名只读原生组件模式。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeComponentSpec {
    /// 授权绑定名，数据包在 `bind` 中引用。
    pub binding: String,
    /// 组件逻辑 ID，数据包声明的 `id` 必须与之一致。
    pub component_id: String,
    /// 核心保留区稳定类型号（禁止 0/1/2 与 mod 区）。
    pub type_id: StableTypeId,
    /// 原生布局/语义 schema 版本，必须 >= 1。
    pub schema_version: u32,
    /// 宿主导出的完整字段集合；数据包只能 `expose` 其子集。
    pub fields: Vec<NativeFieldSpec>,
    persistent: bool,
}

impl NativeComponentSpec {
    /// 构造原生组件模式，字段通过 [`Self::with_fields`] 补充。
    #[must_use]
    pub fn new(
        binding: impl Into<String>,
        component_id: impl Into<String>,
        type_id: StableTypeId,
        schema_version: u32,
    ) -> Self {
        Self {
            binding: binding.into(),
            component_id: component_id.into(),
            type_id,
            schema_version,
            fields: Vec::new(),
            persistent: false,
        }
    }

    /// 添加字段模式；重复/非法在注册时统一拒绝。
    #[must_use]
    pub fn with_fields(mut self, fields: impl IntoIterator<Item = NativeFieldSpec>) -> Self {
        self.fields.extend(fields);
        self
    }

    /// 按字段 ID 查找模式。
    #[must_use]
    pub fn field(&self, id: FieldId) -> Option<&NativeFieldSpec> {
        self.fields.iter().find(|field| field.id == id)
    }

    /// 按字段名查找模式。
    #[must_use]
    pub fn field_by_name(&self, name: &str) -> Option<&NativeFieldSpec> {
        self.fields.iter().find(|field| field.name == name)
    }

    /// 是否注册了受信恢复构造器且定义可持久化。
    #[must_use]
    pub const fn is_persistent(&self) -> bool {
        self.persistent
    }
}

/// 原生组件注册被拒绝的原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NativeRegistrationError {
    /// 稳定类型号必须是核心区 3..=999。
    InvalidTypeId(StableTypeId),
    /// schema 版本必须 >= 1。
    InvalidSchemaVersion(u32),
    /// 绑定名或组件 ID 非法/占用保留名称。
    InvalidName(String),
    /// 绑定名重复。
    DuplicateBinding(String),
    /// 组件 ID 重复。
    DuplicateComponentId(String),
    /// 稳定类型号重复。
    DuplicateTypeId(StableTypeId),
    /// 同一个 Rust 组件类型已绑定到其他逻辑原生组件。
    DuplicateComponentType,
    /// 宿主保留组件类型（如 `StableEntityId`）不能注册为普通原生组件。
    ReservedComponentType,
    /// 原生组件至少导出一个字段。
    EmptyFields,
    /// 字段名非法。
    InvalidFieldName(String),
    /// 字段 ID 不能为 0。
    InvalidFieldId(FieldId),
    /// 字段名重复。
    DuplicateFieldName(String),
    /// 字段 ID 重复。
    DuplicateFieldId(FieldId),
}

impl fmt::Display for NativeRegistrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTypeId(id) => {
                write!(f, "原生组件稳定类型号 {id} 必须位于核心区 3..=999")
            }
            Self::InvalidSchemaVersion(version) => {
                write!(f, "原生组件 schema 版本 {version} 必须 >= 1")
            }
            Self::InvalidName(name) => write!(f, "原生组件名称 {name} 非法或占用保留名称"),
            Self::DuplicateBinding(binding) => write!(f, "原生绑定名 {binding} 重复"),
            Self::DuplicateComponentId(id) => write!(f, "原生组件 ID {id} 重复"),
            Self::DuplicateTypeId(id) => write!(f, "原生稳定类型号 {id} 重复"),
            Self::DuplicateComponentType => {
                write!(f, "同一个 Rust 组件类型不能注册为多个原生逻辑组件")
            }
            Self::ReservedComponentType => write!(f, "宿主保留组件类型不能注册为普通原生组件"),
            Self::EmptyFields => write!(f, "原生组件至少导出一个字段"),
            Self::InvalidFieldName(name) => write!(f, "原生字段名 {name} 非法"),
            Self::InvalidFieldId(id) => write!(f, "原生字段 ID {} 必须 >= 1", id.get()),
            Self::DuplicateFieldName(name) => write!(f, "原生字段名 {name} 重复"),
            Self::DuplicateFieldId(id) => write!(f, "原生字段 ID {} 重复", id.get()),
        }
    }
}

impl std::error::Error for NativeRegistrationError {}

type NativeFields = BTreeMap<FieldId, FieldValue>;
type NativeReadFn<T> = fn(&T, FieldId) -> Option<FieldValue>;
type NativeRestoreFn<T> = fn(&NativeFields) -> Result<T, String>;
type NativeInsertFn = Box<dyn FnOnce(&mut World, Entity) + Send>;
type NativeConstructResult = Result<NativeInsertFn, String>;

trait NativeAccess: Send + Sync {
    fn read_filtered(
        &self,
        entity: FilteredEntityRef<'_, '_>,
        field: FieldId,
    ) -> Option<FieldValue>;
    fn read_world(&self, world: &World, entity: Entity, field: FieldId) -> Option<FieldValue>;
    fn can_construct(&self) -> bool;
    fn construct(&self, fields: &NativeFields) -> Option<NativeConstructResult>;
}

struct TypedNativeAccess<T: Component> {
    read: NativeReadFn<T>,
    restore: Option<NativeRestoreFn<T>>,
}

impl<T: Component> NativeAccess for TypedNativeAccess<T> {
    fn read_filtered(
        &self,
        entity: FilteredEntityRef<'_, '_>,
        field: FieldId,
    ) -> Option<FieldValue> {
        read_from_filtered::<T>(entity, field, self.read)
    }

    fn read_world(&self, world: &World, entity: Entity, field: FieldId) -> Option<FieldValue> {
        read_from_world::<T>(world, entity, field, self.read)
    }

    fn can_construct(&self) -> bool {
        self.restore.is_some()
    }

    fn construct(&self, fields: &NativeFields) -> Option<NativeConstructResult> {
        let restore = self.restore?;
        match restore(fields) {
            Ok(component) => Some(Ok(Box::new(move |world: &mut World, entity: Entity| {
                world.entity_mut(entity).insert(component);
            }))),
            Err(message) => Some(Err(message)),
        }
    }
}

fn register_component<T: Component>(world: &mut World) -> ComponentId {
    world.register_component::<T>()
}

fn read_from_filtered<T: Component>(
    entity: FilteredEntityRef<'_, '_>,
    field: FieldId,
    read: NativeReadFn<T>,
) -> Option<FieldValue> {
    let component = entity.get::<T>()?;
    read(component, field)
}

fn read_from_world<T: Component>(
    world: &World,
    entity: Entity,
    field: FieldId,
    read: NativeReadFn<T>,
) -> Option<FieldValue> {
    let component = world.get::<T>(entity)?;
    read(component, field)
}

struct NativeComponentEntry {
    spec: NativeComponentSpec,
    rust_type: TypeId,
    register: fn(&mut World) -> ComponentId,
    access: Arc<dyn NativeAccess>,
}

/// 独立宿主原生注册表：随 `CompiledSimulation` 交给安装阶段，但不进入冻结身份。
#[derive(Clone, Default)]
pub struct NativeHostRegistry {
    by_binding: BTreeMap<String, Arc<NativeComponentEntry>>,
    binding_by_id: BTreeMap<String, String>,
    binding_by_type: BTreeMap<StableTypeId, String>,
}

impl fmt::Debug for NativeHostRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeHostRegistry")
            .field(
                "components",
                &self
                    .by_binding
                    .values()
                    .map(|entry| &entry.spec)
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// 单个 World 内由宿主注册函数取得的 `ComponentId` 表。
///
/// 这是一次绑定的临时产物，可随目标 World 重建，不进入冻结定义或存档。
#[derive(Clone, Debug)]
pub struct NativeWorldBindings {
    world_id: WorldId,
    component_ids: BTreeMap<StableTypeId, ComponentId>,
}

impl NativeWorldBindings {
    /// 仅当传入的 `World` 是绑定时登记的那个 World 才返回本地 `ComponentId`。
    #[must_use]
    pub fn component_id_in(&self, world: &World, type_id: StableTypeId) -> Option<ComponentId> {
        (world.id() == self.world_id)
            .then(|| self.component_ids.get(&type_id).copied())
            .flatten()
    }

    /// 是否包含该原生组件（`ComponentId` 仍必须经 [`Self::component_id_in`] 绑定 World）。
    #[must_use]
    pub fn contains(&self, type_id: StableTypeId) -> bool {
        self.component_ids.contains_key(&type_id)
    }
}

impl NativeHostRegistry {
    /// 注册一个宿主原生只读组件；访问器仅在安全 Rust 泛型 `T: Component` 上构造。
    pub fn register<T: Component>(
        &mut self,
        spec: NativeComponentSpec,
        read: NativeReadFn<T>,
    ) -> Result<(), NativeRegistrationError> {
        self.register_with_restore(spec, read, None)
    }

    /// 注册带受信恢复构造器的原生只读组件。
    pub fn register_persistent<T: Component>(
        &mut self,
        spec: NativeComponentSpec,
        read: NativeReadFn<T>,
        restore: NativeRestoreFn<T>,
    ) -> Result<(), NativeRegistrationError> {
        self.register_with_restore(spec, read, Some(restore))
    }

    fn register_with_restore<T: Component>(
        &mut self,
        mut spec: NativeComponentSpec,
        read: NativeReadFn<T>,
        restore: Option<NativeRestoreFn<T>>,
    ) -> Result<(), NativeRegistrationError> {
        // `persistent` 是注册入口推导的派生状态，不接受克隆 spec 残留的标志。
        spec.persistent = restore.is_some();
        validate_spec(&spec)?;
        if self.by_binding.contains_key(&spec.binding) {
            return Err(NativeRegistrationError::DuplicateBinding(spec.binding));
        }
        if self.binding_by_id.contains_key(&spec.component_id) {
            return Err(NativeRegistrationError::DuplicateComponentId(
                spec.component_id,
            ));
        }
        if self.binding_by_type.contains_key(&spec.type_id) {
            return Err(NativeRegistrationError::DuplicateTypeId(spec.type_id));
        }
        let rust_type = TypeId::of::<T>();
        if rust_type == TypeId::of::<StableEntityId>() {
            return Err(NativeRegistrationError::ReservedComponentType);
        }
        if self
            .by_binding
            .values()
            .any(|entry| entry.rust_type == rust_type)
        {
            return Err(NativeRegistrationError::DuplicateComponentType);
        }
        self.insert_entry(Arc::new(NativeComponentEntry {
            spec,
            rust_type,
            register: register_component::<T>,
            access: Arc::new(TypedNativeAccess::<T> { read, restore }),
        }));
        Ok(())
    }

    fn insert_entry(&mut self, entry: Arc<NativeComponentEntry>) {
        self.binding_by_id
            .insert(entry.spec.component_id.clone(), entry.spec.binding.clone());
        self.binding_by_type
            .insert(entry.spec.type_id, entry.spec.binding.clone());
        self.by_binding.insert(entry.spec.binding.clone(), entry);
    }

    /// 按绑定名查找宿主注册模式。
    #[must_use]
    pub fn spec_by_binding(&self, binding: &str) -> Option<&NativeComponentSpec> {
        self.by_binding.get(binding).map(|entry| &entry.spec)
    }

    /// 按授权组件 ID 查找宿主注册模式。
    #[must_use]
    pub fn spec_by_component_id(&self, component_id: &str) -> Option<&NativeComponentSpec> {
        self.binding_by_id
            .get(component_id)
            .and_then(|binding| self.by_binding.get(binding))
            .map(|entry| &entry.spec)
    }

    /// 按稳定类型号查找宿主注册模式。
    #[must_use]
    pub fn spec_by_type_id(&self, type_id: StableTypeId) -> Option<&NativeComponentSpec> {
        self.binding_by_type
            .get(&type_id)
            .and_then(|binding| self.by_binding.get(binding))
            .map(|entry| &entry.spec)
    }

    /// 遍历全部已授权原生组件模式。
    pub fn specs(&self) -> impl Iterator<Item = &NativeComponentSpec> {
        self.by_binding.values().map(|entry| &entry.spec)
    }

    /// 判别两个注册表是否指向同一组宿主绑定实现。
    ///
    /// 绑定名、完整 spec（含类型号、schema 版本与字段模式）必须一致，且访问器
    /// 必须来自同一份 `Arc` 注册，避免同名同 schema 却偷换读取器。
    #[must_use]
    pub fn same_accessors(&self, other: &Self) -> bool {
        self.by_binding.len() == other.by_binding.len()
            && self.by_binding.iter().all(|(binding, entry)| {
                other.by_binding.get(binding).is_some_and(|other_entry| {
                    entry.spec == other_entry.spec
                        && entry.rust_type == other_entry.rust_type
                        && Arc::ptr_eq(&entry.access, &other_entry.access)
                })
            })
    }

    /// 在目标 World 中调用类型擦除注册函数，返回绑定该 World 的 `ComponentId` 表。
    pub fn register_world(&self, world: &mut World) -> NativeWorldBindings {
        let world_id = world.id();
        let component_ids = self
            .by_binding
            .values()
            .map(|entry| (entry.spec.type_id, (entry.register)(world)))
            .collect();
        NativeWorldBindings {
            world_id,
            component_ids,
        }
    }

    /// 从 `FilteredEntityRef` 按稳定类型号和字段 ID 读取原生字段。
    #[must_use]
    pub fn read_filtered(
        &self,
        type_id: StableTypeId,
        entity: FilteredEntityRef<'_, '_>,
        field: FieldId,
    ) -> Option<FieldValue> {
        let binding = self.binding_by_type.get(&type_id)?;
        self.read_filtered_by_binding(binding, entity, field)
    }

    /// 从 `FilteredEntityRef` 按绑定名和字段 ID 读取原生字段。
    #[must_use]
    pub fn read_filtered_by_binding(
        &self,
        binding: &str,
        entity: FilteredEntityRef<'_, '_>,
        field: FieldId,
    ) -> Option<FieldValue> {
        let entry = self.by_binding.get(binding)?;
        let field_spec = entry.spec.field(field)?;
        let value = entry.access.read_filtered(entity, field)?;
        field_spec.field_type.matches(value).then_some(value)
    }

    /// 从 `World` 按稳定类型号和字段 ID 读取原生字段。
    #[must_use]
    pub fn read_world(
        &self,
        type_id: StableTypeId,
        world: &World,
        entity: Entity,
        field: FieldId,
    ) -> Option<FieldValue> {
        let binding = self.binding_by_type.get(&type_id)?;
        self.read_world_by_binding(binding, world, entity, field)
    }

    /// 从 `World` 按绑定名和字段 ID 读取原生字段。
    #[must_use]
    pub fn read_world_by_binding(
        &self,
        binding: &str,
        world: &World,
        entity: Entity,
        field: FieldId,
    ) -> Option<FieldValue> {
        let entry = self.by_binding.get(binding)?;
        let field_spec = entry.spec.field(field)?;
        let value = entry.access.read_world(world, entity, field)?;
        field_spec.field_type.matches(value).then_some(value)
    }

    /// 该类型是否注册了受信恢复构造器。
    pub(crate) fn can_construct(&self, type_id: StableTypeId) -> bool {
        self.binding_by_type
            .get(&type_id)
            .and_then(|binding| self.by_binding.get(binding))
            .is_some_and(|entry| entry.spec.persistent && entry.access.can_construct())
    }

    /// 预构造原生组件：校验完整字段集与类型后调用受信恢复器，不修改 World。
    ///
    /// 返回 `None` 表示未注册恢复器；`Some(Err)` 为恢复器拒绝或字段不完整；
    /// `Some(Ok(insert))` 是成功后可在提交阶段安全插入正确类型的闭包。
    pub(crate) fn construct_component(
        &self,
        type_id: StableTypeId,
        fields: &NativeFields,
    ) -> Option<NativeConstructResult> {
        let entry = self
            .binding_by_type
            .get(&type_id)
            .and_then(|binding| self.by_binding.get(binding))?;
        if !entry.spec.persistent || !entry.access.can_construct() {
            return None;
        }
        if fields.len() != entry.spec.fields.len() {
            return Some(Err("原生组件字段集合不完整".to_string()));
        }
        for field in &entry.spec.fields {
            let Some(value) = fields.get(&field.id) else {
                return Some(Err(format!("原生组件缺少字段 {}", field.name)));
            };
            if !field.field_type.matches(*value) {
                return Some(Err(format!("原生组件字段 {} 类型不匹配", field.name)));
            }
        }
        entry.access.construct(fields)
    }

    /// 只保留冻结定义实际绑定的原生组件及已导出字段。
    pub(crate) fn restrict_to_definition(&self, definition: &FrozenDefinition) -> Self {
        let mut restricted = Self::default();
        for component in definition.components() {
            let Some(binding) = &component.binding else {
                continue;
            };
            let Some(entry) = self.by_binding.get(&binding.name) else {
                continue;
            };
            if entry.spec.component_id != component.id
                || entry.spec.type_id != component.type_id
                || entry.spec.schema_version != component.version
            {
                continue;
            }
            let full_exposure = fields_fully_exposed(&entry.spec, &component.fields);
            let mut spec = entry.spec.clone();
            spec.persistent = entry.spec.persistent && full_exposure;
            spec.fields.retain(|field| {
                component.fields.get(&field.name).is_some_and(|exposed| {
                    exposed.id == field.id && exposed.value_type == field.field_type.value_type()
                })
            });
            restricted.insert_entry(Arc::new(NativeComponentEntry {
                spec,
                rust_type: entry.rust_type,
                register: entry.register,
                access: entry.access.clone(),
            }));
        }
        restricted
    }
}

impl super::HostAuthorization {
    /// 注册可信持久原生只读组件：字段访问器 + 完整字段集恢复构造器。
    pub fn register_persistent_native_component<T: Component>(
        &mut self,
        spec: NativeComponentSpec,
        read: NativeReadFn<T>,
        restore: NativeRestoreFn<T>,
    ) -> Result<(), NativeRegistrationError> {
        self.natives.register_persistent::<T>(spec, read, restore)
    }
}

/// 校验宿主注册模式；编译与注册共用同一套约束。
pub(crate) fn validate_spec(spec: &NativeComponentSpec) -> Result<(), NativeRegistrationError> {
    if spec.type_id.partition() != IdPartition::Core || matches!(spec.type_id.get(), 1 | 2) {
        return Err(NativeRegistrationError::InvalidTypeId(spec.type_id));
    }
    if spec.schema_version == 0 {
        return Err(NativeRegistrationError::InvalidSchemaVersion(
            spec.schema_version,
        ));
    }
    if !valid_namespaced_name(&spec.binding)
        || !valid_namespaced_name(&spec.component_id)
        || spec.binding == STABLE_ENTITY_ID_BINDING
        || spec.component_id == ENGINE_IDENTITY
    {
        return Err(NativeRegistrationError::InvalidName(format!(
            "{} / {}",
            spec.binding, spec.component_id
        )));
    }
    if spec.fields.is_empty() {
        return Err(NativeRegistrationError::EmptyFields);
    }
    let mut names = BTreeMap::new();
    let mut ids = BTreeMap::new();
    for field in &spec.fields {
        if !valid_field_name(&field.name) {
            return Err(NativeRegistrationError::InvalidFieldName(
                field.name.clone(),
            ));
        }
        if field.id.get() == 0 {
            return Err(NativeRegistrationError::InvalidFieldId(field.id));
        }
        if names.insert(field.name.as_str(), field.id).is_some() {
            return Err(NativeRegistrationError::DuplicateFieldName(
                field.name.clone(),
            ));
        }
        if ids.insert(field.id, field.name.as_str()).is_some() {
            return Err(NativeRegistrationError::DuplicateFieldId(field.id));
        }
    }
    Ok(())
}

fn valid_namespaced_name(name: &str) -> bool {
    let Some((package, local)) = name.split_once(':') else {
        return false;
    };
    !package.is_empty()
        && package.len() <= 64
        && package
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        && valid_field_name(local)
}

fn fields_fully_exposed(
    spec: &NativeComponentSpec,
    exposed: &BTreeMap<String, FieldDefinition>,
) -> bool {
    spec.fields.len() == exposed.len()
        && spec.fields.iter().all(|field| {
            exposed.get(&field.name).is_some_and(|exposed| {
                exposed.id == field.id && exposed.value_type == field.field_type.value_type()
            })
        })
}

/// 把宿主模式转换为冻结定义中的只读原生组件。
pub(crate) fn component_definition(
    spec: &NativeComponentSpec,
    exposed: BTreeMap<String, FieldDefinition>,
) -> ComponentDefinition {
    let persist = spec.persistent && fields_fully_exposed(spec, &exposed);
    ComponentDefinition {
        id: spec.component_id.clone(),
        type_id: spec.type_id,
        version: spec.schema_version,
        persist,
        access: Access::ReadOnly,
        binding: Some(super::NativeBinding {
            name: spec.binding.clone(),
        }),
        fields: exposed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Component)]
    struct Probe {
        count: i32,
        enabled: bool,
    }

    fn read_probe(probe: &Probe, field: FieldId) -> Option<FieldValue> {
        match field.get() {
            1 => Some(FieldValue::I32(probe.count)),
            2 => Some(FieldValue::Bool(probe.enabled)),
            _ => None,
        }
    }

    fn read_probe_negated(probe: &Probe, field: FieldId) -> Option<FieldValue> {
        match field.get() {
            1 => Some(FieldValue::I32(-probe.count)),
            2 => Some(FieldValue::Bool(!probe.enabled)),
            _ => None,
        }
    }

    fn probe_spec() -> NativeComponentSpec {
        NativeComponentSpec::new("test:probe", "test:probe", StableTypeId::new(321), 2).with_fields(
            [
                NativeFieldSpec::i32("count", FieldId::new(1)),
                NativeFieldSpec::bool("enabled", FieldId::new(2)),
            ],
        )
    }

    #[test]
    fn safe_registry_binds_component_id_and_reads_filtered_and_world() {
        let mut registry = NativeHostRegistry::default();
        registry
            .register::<Probe>(probe_spec(), read_probe)
            .unwrap();

        let mut world = World::new();
        let bindings = registry.register_world(&mut world);
        let type_id = StableTypeId::new(321);
        assert_eq!(
            bindings.component_id_in(&world, type_id),
            world.component_id::<Probe>()
        );
        let other_world = World::new();
        assert_eq!(bindings.component_id_in(&other_world, type_id), None);
        let entity = world
            .spawn(Probe {
                count: -7,
                enabled: true,
            })
            .id();

        assert_eq!(
            registry.read_world(type_id, &world, entity, FieldId::new(1)),
            Some(FieldValue::I32(-7))
        );
        assert_eq!(
            registry.read_world_by_binding("test:probe", &world, entity, FieldId::new(2)),
            Some(FieldValue::Bool(true))
        );
        let entity_ref = world.get_entity(entity).unwrap();
        let filtered = FilteredEntityRef::from(entity_ref);
        assert_eq!(
            registry.read_filtered(type_id, filtered, FieldId::new(2)),
            Some(FieldValue::Bool(true))
        );
        assert_eq!(
            registry.read_filtered(type_id, filtered, FieldId::new(9)),
            None
        );
    }

    #[test]
    fn registration_rejects_reserved_ids_bad_versions_and_duplicates() {
        let mut registry = NativeHostRegistry::default();
        let read = |probe: &Probe, field: FieldId| read_probe(probe, field);

        for type_id in [0, 1, 2, 1000, 10_000] {
            let spec =
                NativeComponentSpec::new("test:bad", "test:bad", StableTypeId::new(type_id), 1)
                    .with_fields([NativeFieldSpec::i32("count", FieldId::new(1))]);
            assert!(matches!(
                registry.register::<Probe>(spec, read),
                Err(NativeRegistrationError::InvalidTypeId(_))
            ));
        }

        let bad_version =
            NativeComponentSpec::new("test:bad", "test:bad", StableTypeId::new(322), 0)
                .with_fields([NativeFieldSpec::i32("count", FieldId::new(1))]);
        assert_eq!(
            registry.register::<Probe>(bad_version, read),
            Err(NativeRegistrationError::InvalidSchemaVersion(0))
        );

        let reserved = NativeComponentSpec::new(
            STABLE_ENTITY_ID_BINDING,
            "test:probe",
            StableTypeId::new(323),
            1,
        )
        .with_fields([NativeFieldSpec::i32("count", FieldId::new(1))]);
        assert!(matches!(
            registry.register::<Probe>(reserved, read),
            Err(NativeRegistrationError::InvalidName(_))
        ));

        let duplicate_id =
            NativeComponentSpec::new("test:dup", "test:dup", StableTypeId::new(324), 1)
                .with_fields([
                    NativeFieldSpec::i32("count", FieldId::new(1)),
                    NativeFieldSpec::bool("count", FieldId::new(2)),
                ]);
        assert_eq!(
            registry.register::<Probe>(duplicate_id, read),
            Err(NativeRegistrationError::DuplicateFieldName("count".into()))
        );

        let duplicate_field_id =
            NativeComponentSpec::new("test:dup_id", "test:dup_id", StableTypeId::new(325), 1)
                .with_fields([
                    NativeFieldSpec::i32("first", FieldId::new(1)),
                    NativeFieldSpec::bool("second", FieldId::new(1)),
                ]);
        assert_eq!(
            registry.register::<Probe>(duplicate_field_id, read),
            Err(NativeRegistrationError::DuplicateFieldId(FieldId::new(1)))
        );

        registry.register::<Probe>(probe_spec(), read).unwrap();
        assert!(matches!(
            registry.register::<Probe>(probe_spec(), read),
            Err(NativeRegistrationError::DuplicateBinding(_))
        ));
        let duplicate_type =
            NativeComponentSpec::new("test:other", "test:other", StableTypeId::new(321), 1)
                .with_fields([NativeFieldSpec::i32("count", FieldId::new(1))]);
        assert_eq!(
            registry.register::<Probe>(duplicate_type, read),
            Err(NativeRegistrationError::DuplicateTypeId(StableTypeId::new(
                321
            )))
        );
    }

    #[test]
    fn same_accessors_requires_identical_spec_and_shared_accessor_registration() {
        let mut first = NativeHostRegistry::default();
        first.register::<Probe>(probe_spec(), read_probe).unwrap();
        let cloned = first.clone();
        assert!(first.same_accessors(&cloned));

        let mut swapped = NativeHostRegistry::default();
        swapped
            .register::<Probe>(probe_spec(), read_probe_negated)
            .unwrap();
        assert!(!first.same_accessors(&swapped));

        let mut recreated = NativeHostRegistry::default();
        recreated
            .register::<Probe>(probe_spec(), read_probe)
            .unwrap();
        assert!(!first.same_accessors(&recreated));

        let mut changed_schema = NativeHostRegistry::default();
        changed_schema
            .register::<Probe>(
                NativeComponentSpec::new("test:probe", "test:probe", StableTypeId::new(321), 3)
                    .with_fields([
                        NativeFieldSpec::i32("count", FieldId::new(1)),
                        NativeFieldSpec::bool("enabled", FieldId::new(2)),
                    ]),
                read_probe,
            )
            .unwrap();
        assert!(!first.same_accessors(&changed_schema));
    }

    #[test]
    fn field_type_mismatch_and_missing_component_return_none() {
        let mut registry = NativeHostRegistry::default();
        let spec =
            NativeComponentSpec::new("test:mismatch", "test:mismatch", StableTypeId::new(326), 1)
                .with_fields([NativeFieldSpec::bool("count", FieldId::new(1))]);
        registry
            .register::<Probe>(spec, |probe, _| Some(FieldValue::I32(probe.count)))
            .unwrap();
        let mut world = World::new();
        let entity = world
            .spawn(Probe {
                count: 1,
                enabled: false,
            })
            .id();
        let empty = world.spawn_empty().id();
        assert_eq!(
            registry.read_world(StableTypeId::new(326), &world, entity, FieldId::new(1)),
            None
        );
        assert_eq!(
            registry.read_world(StableTypeId::new(326), &world, empty, FieldId::new(1)),
            None
        );
    }

    #[test]
    fn restriction_keeps_only_declared_component_and_exposed_fields() {
        let mut registry = NativeHostRegistry::default();
        registry
            .register::<Probe>(probe_spec(), read_probe)
            .unwrap();
        let spec = registry.spec_by_binding("test:probe").unwrap();
        let mut exposed = BTreeMap::new();
        exposed.insert(
            "count".to_string(),
            spec.field_by_name("count").unwrap().definition(),
        );
        let definition = FrozenDefinition::from_parts(
            BTreeMap::from([(
                spec.component_id.clone(),
                component_definition(spec, exposed),
            )]),
            BTreeMap::new(),
        );
        let restricted = registry.restrict_to_definition(&definition);
        let restricted_spec = restricted.spec_by_binding("test:probe").unwrap();
        assert_eq!(restricted_spec.fields.len(), 1);
        assert_eq!(restricted_spec.fields[0].name, "count");
        assert_eq!(restricted_spec.schema_version, 2);
        assert_eq!(restricted_spec.type_id, StableTypeId::new(321));

        let component = definition.component("test:probe").unwrap();
        assert_eq!(component.version, 2);
        assert_eq!(component.access, Access::ReadOnly);
        assert_eq!(component.fields["count"].default, None);
    }

    fn restore_probe(fields: &NativeFields) -> Result<Probe, String> {
        match (fields.get(&FieldId::new(1)), fields.get(&FieldId::new(2))) {
            (Some(FieldValue::I32(count)), Some(FieldValue::Bool(enabled))) => Ok(Probe {
                count: *count,
                enabled: *enabled,
            }),
            _ => Err("probe 字段不完整".to_string()),
        }
    }

    fn read_identity(identity: &StableEntityId, field: FieldId) -> Option<FieldValue> {
        (field.get() == 1).then_some(FieldValue::I32(identity.0 as i32))
    }

    fn restore_identity(fields: &NativeFields) -> Result<StableEntityId, String> {
        match fields.get(&FieldId::new(1)) {
            Some(FieldValue::I32(value)) => Ok(StableEntityId(*value as u64)),
            _ => Err("identity 字段不合法".to_string()),
        }
    }

    #[test]
    fn registration_rejects_duplicate_rust_component_types_and_reserved_identity() {
        let mut registry = NativeHostRegistry::default();
        registry
            .register::<Probe>(probe_spec(), read_probe)
            .unwrap();

        let second_type = NativeComponentSpec::new(
            "test:probe_two",
            "test:probe_two",
            StableTypeId::new(327),
            1,
        )
        .with_fields([NativeFieldSpec::i32("count", FieldId::new(1))]);
        assert_eq!(
            registry.register::<Probe>(second_type.clone(), read_probe),
            Err(NativeRegistrationError::DuplicateComponentType)
        );
        assert_eq!(
            registry.register_persistent::<Probe>(second_type, read_probe, restore_probe),
            Err(NativeRegistrationError::DuplicateComponentType)
        );
        assert_eq!(registry.specs().count(), 1);

        let mut reserved = NativeHostRegistry::default();
        let identity_spec = NativeComponentSpec::new(
            "test:identity_alias",
            "test:identity_alias",
            StableTypeId::new(328),
            1,
        )
        .with_fields([NativeFieldSpec::i32("value", FieldId::new(1))]);
        assert_eq!(
            reserved.register::<StableEntityId>(identity_spec.clone(), read_identity),
            Err(NativeRegistrationError::ReservedComponentType)
        );
        assert_eq!(
            reserved.register_persistent::<StableEntityId>(
                identity_spec,
                read_identity,
                restore_identity
            ),
            Err(NativeRegistrationError::ReservedComponentType)
        );
        assert_eq!(reserved.specs().count(), 0);

        // 既有重复键错误保持优先于 Rust TypeId 冲突。
        assert!(matches!(
            registry.register::<Probe>(probe_spec(), read_probe),
            Err(NativeRegistrationError::DuplicateBinding(_))
        ));
        let duplicate_id =
            NativeComponentSpec::new("test:other", "test:probe", StableTypeId::new(329), 1)
                .with_fields([NativeFieldSpec::i32("count", FieldId::new(1))]);
        assert!(matches!(
            registry.register::<Probe>(duplicate_id, read_probe),
            Err(NativeRegistrationError::DuplicateComponentId(_))
        ));
        let duplicate_type =
            NativeComponentSpec::new("test:other", "test:other", StableTypeId::new(321), 1)
                .with_fields([NativeFieldSpec::i32("count", FieldId::new(1))]);
        assert_eq!(
            registry.register::<Probe>(duplicate_type, read_probe),
            Err(NativeRegistrationError::DuplicateTypeId(StableTypeId::new(
                321
            )))
        );
    }

    #[test]
    fn read_only_reregistration_clears_cloned_persistent_flag() {
        let mut persistent = NativeHostRegistry::default();
        persistent
            .register_persistent::<Probe>(probe_spec(), read_probe, restore_probe)
            .unwrap();
        let mut cloned = persistent
            .spec_by_binding("test:probe")
            .expect("持久组件应存在")
            .clone();
        assert!(cloned.is_persistent());
        cloned.binding = "test:probe_readonly".to_string();
        cloned.component_id = "test:probe_readonly".to_string();
        cloned.type_id = StableTypeId::new(330);

        let mut read_only = NativeHostRegistry::default();
        read_only.register::<Probe>(cloned, read_probe).unwrap();
        let spec = read_only
            .spec_by_binding("test:probe_readonly")
            .expect("只读组件应存在");
        assert!(!spec.is_persistent());
        assert!(!read_only.can_construct(StableTypeId::new(330)));
        let exposed = spec
            .fields
            .iter()
            .map(|field| (field.name.clone(), field.definition()))
            .collect();
        assert!(!component_definition(spec, exposed).persist);
    }

    #[test]
    fn partial_exposure_restriction_disables_native_construction() {
        let mut registry = NativeHostRegistry::default();
        registry
            .register_persistent::<Probe>(probe_spec(), read_probe, restore_probe)
            .unwrap();
        let spec = registry.spec_by_binding("test:probe").unwrap();
        let mut exposed = BTreeMap::new();
        exposed.insert(
            "count".to_string(),
            spec.field_by_name("count").unwrap().definition(),
        );
        let definition = FrozenDefinition::from_parts(
            BTreeMap::from([(
                spec.component_id.clone(),
                component_definition(spec, exposed),
            )]),
            BTreeMap::new(),
        );
        let restricted = registry.restrict_to_definition(&definition);
        let restricted_spec = restricted.spec_by_binding("test:probe").unwrap();
        assert!(!restricted_spec.is_persistent());
        assert!(!restricted.can_construct(StableTypeId::new(321)));
        assert!(restricted
            .construct_component(StableTypeId::new(321), &BTreeMap::new())
            .is_none());
    }
}
