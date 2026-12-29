//! 动态生命/饥饿宿主存储模式（RFC §7.4）。
//!
//! 本模块提供与原生 `ExactHealth` / `Hunger` 同逻辑的 JSONC 动态组件模式：组件 ID、
//! 稳定类型号、字段、schema 版本、受众和原生存规则 JSONC 均与原生模式一致，但
//! 权威值只存放在 `DynamicWorld` 的动态字节布局中。每个 `World` 只能选择一种存储
//! 实现持有真值；本模块在绑定与每次读写/结算前都拒绝同一 `World` 中同时存在原生
//! 生存组件。
//!
//! 本模块不修改 `death.rs` 的现有接线，只提供宿主构造、模式检测、初始化、约束
//! 校验、读写与原子伤害结算接口，供后续系统接入。

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use bevy::prelude::{Entity, Resource, World};
use game_engine::definition::{
    Access, Audience, CompiledSimulation, DeclarationFile, FieldId, FieldValue, FrozenDefinition,
    StableTypeId, ValueType,
};
use game_engine::dynamic::{DynamicError, DynamicValue, DynamicWorld};
use game_engine::modding::{preflight_api4, ManifestInput};
use game_engine::simulation::{Budget, HostRequestOutput};

use crate::gameplay::survival::{Hunger, SurvivalDefaults};
use crate::privacy::ExactHealth;
use crate::static_data::prototype::Prototype;

pub use super::binding::SurvivalField;
use super::binding::{
    HEALTH_COMPONENT, HEALTH_CURRENT_ID, HEALTH_MAX_ID, HUNGER_COMPONENT, HUNGER_CURRENT_ID,
    HUNGER_MAX_ID,
};
use super::host::{
    survival_capabilities, CompiledSurvivalHost, SurvivalCompileError, CORE_RULES_PATH,
    CORE_SURVIVAL_RULES,
};
use super::native::{
    core_view_file, host_authorization, HEALTH_TYPE_ID, HUNGER_TYPE_ID, SURVIVAL_SCHEMA_VERSION,
};

/// 动态生存声明在可信 core 包中的相对路径。
pub const CORE_DYNAMIC_DECLARATION_PATH: &str = "data/dynamic_survival.jsonc";
/// 动态生存声明的内嵌 JSONC 原文。
pub const CORE_DYNAMIC_SURVIVAL_DECLARATION: &str = include_str!("data/dynamic_survival.jsonc");
/// 含动态生存声明、原始规则 JSONC 与核心视图的可信 core 清单。
pub const CORE_DYNAMIC_MANIFEST: &str = r#"{"id":"core","version":1,"engine_api":4,"declarations":["data/dynamic_survival.jsonc"],"rules":["rules/survival.jsonc"],"views":["views/survival.jsonc"]}"#;

/// 宿主可信 core 动态生存清单输入；普通 `ManifestInput::new` 不能伪造。
#[must_use]
pub fn trusted_dynamic_core_manifest() -> ManifestInput {
    ManifestInput::trusted_core("core/mod.json", CORE_DYNAMIC_MANIFEST)
}

/// 编译可信 core 动态生存声明与原始饥饿/死亡规则。
pub fn compile_dynamic_survival_simulation() -> Result<CompiledSimulation, SurvivalCompileError> {
    let declarations = [DeclarationFile::new(
        "core",
        CORE_DYNAMIC_DECLARATION_PATH,
        CORE_DYNAMIC_SURVIVAL_DECLARATION,
    )];
    let rules = [DeclarationFile::new(
        "core",
        CORE_RULES_PATH,
        CORE_SURVIVAL_RULES,
    )];
    let preflight = preflight_api4(&[trusted_dynamic_core_manifest()])?;
    let host = host_authorization()?;
    let capabilities = survival_capabilities()?;
    let views = [core_view_file()];
    Ok(preflight.compile_simulation(&declarations, &rules, &views, &host, &capabilities)?)
}

fn matches_dynamic_component(
    definition: &FrozenDefinition,
    component_id: &str,
    type_id: StableTypeId,
    current_id: FieldId,
    max_id: FieldId,
    audience: Audience,
) -> bool {
    let Some(component) = definition.component(component_id) else {
        return false;
    };
    if component.type_id != type_id
        || component.version != SURVIVAL_SCHEMA_VERSION
        || !component.persist
        || component.access != Access::ReadWrite
        || component.binding.is_some()
        || component.fields.len() != 2
    {
        return false;
    }
    let Some(current) = component.field("current") else {
        return false;
    };
    let Some(max) = component.field("max") else {
        return false;
    };
    current.id == current_id
        && current.value_type == ValueType::I32
        && current.audience == audience
        && max.id == max_id
        && max.value_type == ValueType::I32
        && max.audience == audience
}

/// 判断冻结定义是否采用与原生同 ID/字段/版本/受众的动态生存布局。
#[must_use]
pub fn is_dynamic_survival_definition(definition: &FrozenDefinition) -> bool {
    matches_dynamic_component(
        definition,
        HEALTH_COMPONENT,
        HEALTH_TYPE_ID,
        HEALTH_CURRENT_ID,
        HEALTH_MAX_ID,
        Audience::ServerOnly,
    ) && matches_dynamic_component(
        definition,
        HUNGER_COMPONENT,
        HUNGER_TYPE_ID,
        HUNGER_CURRENT_ID,
        HUNGER_MAX_ID,
        Audience::Owner,
    )
}

/// 判断已编译模拟是否为动态生存宿主模式。
#[must_use]
pub fn is_dynamic_survival_simulation(simulation: &CompiledSimulation) -> bool {
    is_dynamic_survival_definition(simulation.definition())
}

/// 判断宿主选择资源是否为动态生存模式。
#[must_use]
pub fn is_dynamic_survival(host: &CompiledSurvivalHost) -> bool {
    is_dynamic_survival_simulation(host.simulation())
}

impl CompiledSurvivalHost {
    /// 从内嵌可信 core 动态声明与原始规则 JSONC 构造动态模式宿主。
    ///
    /// 声明仍经同一 `host_authorization()` 校验：`core:health` / `core:hunger`
    /// 的核心保留类型号、版本、完整字段与持久化能力必须与宿主原生注册表一致。
    pub fn dynamic_builtin() -> Result<Self, SurvivalCompileError> {
        Ok(Self::new(
            compile_dynamic_survival_simulation()?,
            Budget::default(),
        ))
    }

    /// 是否为动态生存存储模式。
    #[must_use]
    pub fn is_dynamic(&self) -> bool {
        is_dynamic_survival(self)
    }

    /// 在目标 `World` 绑定动态生存存储；非动态宿主直接拒绝。
    pub fn dynamic_storage(
        &self,
        world: &mut World,
    ) -> Result<DynamicSurvivalStorage, SurvivalStorageError> {
        DynamicSurvivalStorage::bind(world, self)
    }
}

/// 动态生存存储或结算错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SurvivalStorageError {
    /// 宿主不是动态生存模式。
    NotDynamicHost,
    /// 同一 World 中已存在原生 `ExactHealth` / `Hunger`，拒绝双份权威。
    NativeAuthorityConflict,
    /// World 中缺少 `SurvivalDefaults` 资源。
    MissingSurvivalDefaults,
    /// 实体缺少 `Prototype` 组件。
    MissingPrototype,
    /// 原型在 `SurvivalDefaults` 中没有生存初值。
    MissingPrototypeDefault { prototype: u32 },
    /// 生命上限必须为正；`current` 允许任意整数（包括负血量）。
    InvalidHealth { current: i32, max: i32 },
    /// 饥饿上限必须为正，且当前值必须在 `0..=max`。
    InvalidHunger { current: i32, max: i32 },
    /// 伤害量必须为正整数。
    InvalidDamageAmount { amount: i32 },
    /// 稳定实体身份 0 为保留值。
    InvalidStableEntityId(u64),
    /// 底层动态组件绑定/访问错误。
    Dynamic(DynamicError),
}

impl std::fmt::Display for SurvivalStorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotDynamicHost => write!(f, "宿主不是动态生存存储模式"),
            Self::NativeAuthorityConflict => write!(
                f,
                "同一 World 中已存在原生生命/饥饿组件，禁止同时持有两份权威存储"
            ),
            Self::MissingSurvivalDefaults => write!(f, "World 缺少 SurvivalDefaults 资源"),
            Self::MissingPrototype => write!(f, "实体缺少 Prototype 组件，无法应用生存初值"),
            Self::MissingPrototypeDefault { prototype } => {
                write!(f, "原型 {prototype} 未在 SurvivalDefaults 中登记生存初值")
            }
            Self::InvalidHealth { current, max } => {
                write!(f, "非法生命值 current={current}, max={max}：max 必须为正")
            }
            Self::InvalidHunger { current, max } => write!(
                f,
                "非法饥饿值 current={current}, max={max}：max 必须为正且 current 须在 0..=max"
            ),
            Self::InvalidDamageAmount { amount } => {
                write!(f, "非法伤害量 {amount}：必须为正整数")
            }
            Self::InvalidStableEntityId(id) => write!(f, "非法稳定实体身份 {id}"),
            Self::Dynamic(error) => write!(f, "动态生存存储错误：{error}"),
        }
    }
}

impl std::error::Error for SurvivalStorageError {}

impl From<DynamicError> for SurvivalStorageError {
    fn from(error: DynamicError) -> Self {
        Self::Dynamic(error)
    }
}

/// 单条已执行的动态伤害结算记录。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DamageApplied {
    pub stable_id: u64,
    pub entity: Entity,
    pub amount: i32,
    pub before: i32,
    pub after: i32,
}

/// 一批伤害请求的结算结果；缺失/重复/无生命组件的主体不会凭空创建，按稳定 ID
/// 升序记入 `missing`。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DamageSettlement {
    pub applied: Vec<DamageApplied>,
    pub missing: Vec<u64>,
}

impl DamageSettlement {
    #[must_use]
    pub fn applied(&self) -> &[DamageApplied] {
        &self.applied
    }

    #[must_use]
    pub fn missing(&self) -> &[u64] {
        &self.missing
    }
}

fn validate_health(health: ExactHealth) -> Result<(), SurvivalStorageError> {
    if health.max <= 0 {
        return Err(SurvivalStorageError::InvalidHealth {
            current: health.current,
            max: health.max,
        });
    }
    Ok(())
}

fn validate_hunger_fields(current: i32, max: i32) -> Result<(), SurvivalStorageError> {
    if max <= 0 || !(0..=max).contains(&current) {
        return Err(SurvivalStorageError::InvalidHunger { current, max });
    }
    Ok(())
}

fn validate_damage_amount(amount: i32) -> Result<(), SurvivalStorageError> {
    if amount <= 0 {
        return Err(SurvivalStorageError::InvalidDamageAmount { amount });
    }
    Ok(())
}

fn ensure_exclusive_authority(world: &World) -> Result<(), SurvivalStorageError> {
    let health = world.component_id::<ExactHealth>();
    let hunger = world.component_id::<Hunger>();
    if health.is_none() && hunger.is_none() {
        return Ok(());
    }
    let has_native = world.archetypes().iter().any(|archetype| {
        !archetype.is_empty()
            && (health.is_some_and(|id| archetype.contains(id))
                || hunger.is_some_and(|id| archetype.contains(id)))
    });
    if has_native {
        Err(SurvivalStorageError::NativeAuthorityConflict)
    } else {
        Ok(())
    }
}

fn unique_stable_entities(world: &World) -> BTreeMap<u64, Entity> {
    let mut by_id = BTreeMap::new();
    let mut duplicates = BTreeSet::new();
    for entity_ref in world.iter_entities() {
        let Some(id) = entity_ref.get::<game_engine::identity::StableEntityId>() else {
            continue;
        };
        let stable_id = id.0;
        if stable_id == 0 || duplicates.contains(&stable_id) {
            continue;
        }
        if by_id.insert(stable_id, entity_ref.id()).is_some() {
            by_id.remove(&stable_id);
            duplicates.insert(stable_id);
        }
    }
    by_id
}

/// 绑定到单个 `World` 的动态生存存储句柄。
#[derive(Clone, Resource)]
pub struct DynamicSurvivalStorage {
    dynamic: DynamicWorld,
}

impl DynamicSurvivalStorage {
    /// 在目标 World 绑定动态宿主定义并取得存储句柄。
    ///
    /// 非动态宿主、或 World 已含原生 `ExactHealth` / `Hunger` 实体时拒绝；同一 World
    /// 已绑定相同动态定义时可幂等重入。
    pub fn bind(
        world: &mut World,
        host: &CompiledSurvivalHost,
    ) -> Result<Self, SurvivalStorageError> {
        if !host.is_dynamic() {
            return Err(SurvivalStorageError::NotDynamicHost);
        }
        ensure_exclusive_authority(world)?;
        let dynamic = DynamicWorld::bind_compiled(world, host.simulation())
            .map_err(SurvivalStorageError::Dynamic)?;
        ensure_exclusive_authority(world)?;
        Ok(Self { dynamic })
    }

    fn raw_read_i32(
        &self,
        world: &World,
        entity: Entity,
        type_id: StableTypeId,
        field_id: FieldId,
    ) -> Result<Option<i32>, SurvivalStorageError> {
        match self.dynamic.read_field(world, entity, type_id, field_id) {
            Ok(DynamicValue::I32(value)) => Ok(Some(value)),
            Ok(_) => Err(SurvivalStorageError::Dynamic(DynamicError::WrongType {
                type_id,
                field: field_id,
            })),
            Err(DynamicError::MissingComponent { .. }) => Ok(None),
            Err(error) => Err(SurvivalStorageError::Dynamic(error)),
        }
    }

    fn read_health_unchecked_authority(
        &self,
        world: &World,
        entity: Entity,
    ) -> Result<Option<ExactHealth>, SurvivalStorageError> {
        let Some(current) = self.raw_read_i32(world, entity, HEALTH_TYPE_ID, HEALTH_CURRENT_ID)?
        else {
            return Ok(None);
        };
        let max = self
            .raw_read_i32(world, entity, HEALTH_TYPE_ID, HEALTH_MAX_ID)?
            .ok_or(SurvivalStorageError::Dynamic(
                DynamicError::MissingComponent {
                    type_id: HEALTH_TYPE_ID,
                },
            ))?;
        let health = ExactHealth { current, max };
        validate_health(health)?;
        Ok(Some(health))
    }

    fn read_hunger_unchecked_authority(
        &self,
        world: &World,
        entity: Entity,
    ) -> Result<Option<Hunger>, SurvivalStorageError> {
        let Some(current) = self.raw_read_i32(world, entity, HUNGER_TYPE_ID, HUNGER_CURRENT_ID)?
        else {
            return Ok(None);
        };
        let max = self
            .raw_read_i32(world, entity, HUNGER_TYPE_ID, HUNGER_MAX_ID)?
            .ok_or(SurvivalStorageError::Dynamic(
                DynamicError::MissingComponent {
                    type_id: HUNGER_TYPE_ID,
                },
            ))?;
        validate_hunger_fields(current, max)?;
        Hunger::new(current, max)
            .map(Some)
            .map_err(|_| SurvivalStorageError::InvalidHunger { current, max })
    }

    /// 读取动态生命；实体缺失返回结构化错误，缺组件返回 `Ok(None)`。
    pub fn read_health(
        &self,
        world: &World,
        entity: Entity,
    ) -> Result<Option<ExactHealth>, SurvivalStorageError> {
        ensure_exclusive_authority(world)?;
        self.read_health_unchecked_authority(world, entity)
    }

    /// 读取动态饥饿；实体缺失返回结构化错误，缺组件返回 `Ok(None)`。
    pub fn read_hunger(
        &self,
        world: &World,
        entity: Entity,
    ) -> Result<Option<Hunger>, SurvivalStorageError> {
        ensure_exclusive_authority(world)?;
        self.read_hunger_unchecked_authority(world, entity)
    }

    /// 同时读取生命与饥饿；任一缺失时返回 `None`，不把缺失伪装成 0。
    pub fn read_survival(
        &self,
        world: &World,
        entity: Entity,
    ) -> Result<Option<(ExactHealth, Hunger)>, SurvivalStorageError> {
        ensure_exclusive_authority(world)?;
        let Some(health) = self.read_health_unchecked_authority(world, entity)? else {
            return Ok(None);
        };
        let Some(hunger) = self.read_hunger_unchecked_authority(world, entity)? else {
            return Ok(None);
        };
        Ok(Some((health, hunger)))
    }

    /// 按稳定字段读取动态值；缺组件返回 `Ok(None)`。
    pub fn read_field(
        &self,
        world: &World,
        entity: Entity,
        field: SurvivalField,
    ) -> Result<Option<i32>, SurvivalStorageError> {
        ensure_exclusive_authority(world)?;
        match field {
            SurvivalField::HealthCurrent => Ok(self
                .read_health_unchecked_authority(world, entity)?
                .map(|health| health.current)),
            SurvivalField::HealthMax => Ok(self
                .read_health_unchecked_authority(world, entity)?
                .map(|health| health.max)),
            SurvivalField::HungerCurrent => Ok(self
                .read_hunger_unchecked_authority(world, entity)?
                .map(|hunger| hunger.current())),
            SurvivalField::HungerMax => Ok(self
                .read_hunger_unchecked_authority(world, entity)?
                .map(|hunger| hunger.max())),
        }
    }

    #[allow(clippy::too_many_arguments)] // 同时传入组件、两个字段 ID 和对应值。
    fn write_raw_pair(
        &self,
        world: &mut World,
        entity: Entity,
        type_id: StableTypeId,
        current_field: FieldId,
        max_field: FieldId,
        current: i32,
        max: i32,
    ) -> Result<(), SurvivalStorageError> {
        let old_current = self
            .raw_read_i32(world, entity, type_id, current_field)?
            .ok_or(SurvivalStorageError::Dynamic(
                DynamicError::MissingComponent { type_id },
            ))?;
        self.raw_read_i32(world, entity, type_id, max_field)?
            .ok_or(SurvivalStorageError::Dynamic(
                DynamicError::MissingComponent { type_id },
            ))?;
        self.dynamic
            .write_field(
                world,
                entity,
                type_id,
                current_field,
                FieldValue::I32(current),
            )
            .map_err(SurvivalStorageError::Dynamic)?;
        if let Err(error) =
            self.dynamic
                .write_field(world, entity, type_id, max_field, FieldValue::I32(max))
        {
            let _ = self.dynamic.write_field(
                world,
                entity,
                type_id,
                current_field,
                FieldValue::I32(old_current),
            );
            return Err(SurvivalStorageError::Dynamic(error));
        }
        Ok(())
    }

    /// 写入完整生命值；保留负血量，要求 `max > 0`，两字段原子回滚。
    pub fn write_health(
        &self,
        world: &mut World,
        entity: Entity,
        health: ExactHealth,
    ) -> Result<(), SurvivalStorageError> {
        ensure_exclusive_authority(world)?;
        validate_health(health)?;
        self.write_raw_pair(
            world,
            entity,
            HEALTH_TYPE_ID,
            HEALTH_CURRENT_ID,
            HEALTH_MAX_ID,
            health.current,
            health.max,
        )
    }

    /// 以裸字段写入生命值；执行相同约束与原子回滚。
    pub fn write_health_values(
        &self,
        world: &mut World,
        entity: Entity,
        current: i32,
        max: i32,
    ) -> Result<(), SurvivalStorageError> {
        self.write_health(world, entity, ExactHealth { current, max })
    }

    /// 写入完整饥饿值；沿用 `Hunger` 约束，两字段原子回滚。
    pub fn write_hunger(
        &self,
        world: &mut World,
        entity: Entity,
        hunger: Hunger,
    ) -> Result<(), SurvivalStorageError> {
        self.write_hunger_values(world, entity, hunger.current(), hunger.max())
    }

    /// 以裸字段写入饥饿值；校验 `max > 0` 与 `0 <= current <= max`。
    pub fn write_hunger_values(
        &self,
        world: &mut World,
        entity: Entity,
        current: i32,
        max: i32,
    ) -> Result<(), SurvivalStorageError> {
        ensure_exclusive_authority(world)?;
        validate_hunger_fields(current, max)?;
        self.write_raw_pair(
            world,
            entity,
            HUNGER_TYPE_ID,
            HUNGER_CURRENT_ID,
            HUNGER_MAX_ID,
            current,
            max,
        )
    }

    /// 按稳定字段写入单个动态值，并校验配对字段约束。
    pub fn write_field(
        &self,
        world: &mut World,
        entity: Entity,
        field: SurvivalField,
        value: i32,
    ) -> Result<(), SurvivalStorageError> {
        ensure_exclusive_authority(world)?;
        match field {
            SurvivalField::HealthCurrent => {
                let old = self.read_health_unchecked_authority(world, entity)?.ok_or(
                    SurvivalStorageError::Dynamic(DynamicError::MissingComponent {
                        type_id: HEALTH_TYPE_ID,
                    }),
                )?;
                let next = ExactHealth {
                    current: value,
                    max: old.max,
                };
                validate_health(next)?;
                self.dynamic
                    .write_field(
                        world,
                        entity,
                        HEALTH_TYPE_ID,
                        HEALTH_CURRENT_ID,
                        FieldValue::I32(value),
                    )
                    .map_err(SurvivalStorageError::Dynamic)
            }
            SurvivalField::HealthMax => {
                let old = self.read_health_unchecked_authority(world, entity)?.ok_or(
                    SurvivalStorageError::Dynamic(DynamicError::MissingComponent {
                        type_id: HEALTH_TYPE_ID,
                    }),
                )?;
                let next = ExactHealth {
                    current: old.current,
                    max: value,
                };
                validate_health(next)?;
                self.dynamic
                    .write_field(
                        world,
                        entity,
                        HEALTH_TYPE_ID,
                        HEALTH_MAX_ID,
                        FieldValue::I32(value),
                    )
                    .map_err(SurvivalStorageError::Dynamic)
            }
            SurvivalField::HungerCurrent => {
                let old = self.read_hunger_unchecked_authority(world, entity)?.ok_or(
                    SurvivalStorageError::Dynamic(DynamicError::MissingComponent {
                        type_id: HUNGER_TYPE_ID,
                    }),
                )?;
                validate_hunger_fields(value, old.max())?;
                self.dynamic
                    .write_field(
                        world,
                        entity,
                        HUNGER_TYPE_ID,
                        HUNGER_CURRENT_ID,
                        FieldValue::I32(value),
                    )
                    .map_err(SurvivalStorageError::Dynamic)
            }
            SurvivalField::HungerMax => {
                let old = self.read_hunger_unchecked_authority(world, entity)?.ok_or(
                    SurvivalStorageError::Dynamic(DynamicError::MissingComponent {
                        type_id: HUNGER_TYPE_ID,
                    }),
                )?;
                validate_hunger_fields(old.current(), value)?;
                self.dynamic
                    .write_field(
                        world,
                        entity,
                        HUNGER_TYPE_ID,
                        HUNGER_MAX_ID,
                        FieldValue::I32(value),
                    )
                    .map_err(SurvivalStorageError::Dynamic)
            }
        }
    }

    /// 同时写入生命与饥饿（两组件整体回滚）。
    pub fn write_survival(
        &self,
        world: &mut World,
        entity: Entity,
        health: ExactHealth,
        hunger: Hunger,
    ) -> Result<(), SurvivalStorageError> {
        ensure_exclusive_authority(world)?;
        validate_health(health)?;
        validate_hunger_fields(hunger.current(), hunger.max())?;
        let old_health = self.read_health_unchecked_authority(world, entity)?.ok_or(
            SurvivalStorageError::Dynamic(DynamicError::MissingComponent {
                type_id: HEALTH_TYPE_ID,
            }),
        )?;
        let _old_hunger = self.read_hunger_unchecked_authority(world, entity)?.ok_or(
            SurvivalStorageError::Dynamic(DynamicError::MissingComponent {
                type_id: HUNGER_TYPE_ID,
            }),
        )?;
        self.write_raw_pair(
            world,
            entity,
            HEALTH_TYPE_ID,
            HEALTH_CURRENT_ID,
            HEALTH_MAX_ID,
            health.current,
            health.max,
        )?;
        if let Err(error) = self.write_raw_pair(
            world,
            entity,
            HUNGER_TYPE_ID,
            HUNGER_CURRENT_ID,
            HUNGER_MAX_ID,
            hunger.current(),
            hunger.max(),
        ) {
            let _ = self.write_raw_pair(
                world,
                entity,
                HEALTH_TYPE_ID,
                HEALTH_CURRENT_ID,
                HEALTH_MAX_ID,
                old_health.current,
                old_health.max,
            );
            return Err(error);
        }
        Ok(())
    }

    fn write_initial(
        &self,
        world: &mut World,
        entity: Entity,
        health: ExactHealth,
        hunger: Hunger,
    ) -> Result<(), SurvivalStorageError> {
        ensure_exclusive_authority(world)?;
        validate_health(health)?;
        validate_hunger_fields(hunger.current(), hunger.max())?;
        if world.get_entity(entity).is_err() {
            return Err(SurvivalStorageError::Dynamic(DynamicError::MissingEntity));
        }
        let old_health = self.read_health_unchecked_authority(world, entity)?;
        let old_hunger = self.read_hunger_unchecked_authority(world, entity)?;
        let mut added_health = false;
        let mut added_hunger = false;
        if old_health.is_none() {
            match self.dynamic.add_component(world, entity, HEALTH_TYPE_ID) {
                Ok(true) => added_health = true,
                Ok(false) => {}
                Err(error) => return Err(SurvivalStorageError::Dynamic(error)),
            }
        }
        if old_hunger.is_none() {
            match self.dynamic.add_component(world, entity, HUNGER_TYPE_ID) {
                Ok(true) => added_hunger = true,
                Ok(false) => {}
                Err(error) => {
                    if added_health {
                        let _ = self.dynamic.remove_component(world, entity, HEALTH_TYPE_ID);
                    }
                    return Err(SurvivalStorageError::Dynamic(error));
                }
            }
        }
        let result = (|| -> Result<(), SurvivalStorageError> {
            self.write_raw_pair(
                world,
                entity,
                HEALTH_TYPE_ID,
                HEALTH_CURRENT_ID,
                HEALTH_MAX_ID,
                health.current,
                health.max,
            )?;
            self.write_raw_pair(
                world,
                entity,
                HUNGER_TYPE_ID,
                HUNGER_CURRENT_ID,
                HUNGER_MAX_ID,
                hunger.current(),
                hunger.max(),
            )?;
            Ok(())
        })();
        if let Err(error) = result {
            if added_health {
                let _ = self.dynamic.remove_component(world, entity, HEALTH_TYPE_ID);
            } else if let Some(old) = old_health {
                let _ = self.write_raw_pair(
                    world,
                    entity,
                    HEALTH_TYPE_ID,
                    HEALTH_CURRENT_ID,
                    HEALTH_MAX_ID,
                    old.current,
                    old.max,
                );
            }
            if added_hunger {
                let _ = self.dynamic.remove_component(world, entity, HUNGER_TYPE_ID);
            } else if let Some(old) = old_hunger {
                let _ = self.write_raw_pair(
                    world,
                    entity,
                    HUNGER_TYPE_ID,
                    HUNGER_CURRENT_ID,
                    HUNGER_MAX_ID,
                    old.current(),
                    old.max(),
                );
            }
            return Err(error);
        }
        Ok(())
    }

    /// 用显式生命/饥饿值初始化实体动态组件；两组件整体成功或回滚。
    pub fn initialize(
        &self,
        world: &mut World,
        entity: Entity,
        health: ExactHealth,
        hunger: Hunger,
    ) -> Result<(), SurvivalStorageError> {
        self.write_initial(world, entity, health, hunger)
    }

    fn default_values_for(
        world: &World,
        entity: Entity,
        defaults: &SurvivalDefaults,
    ) -> Result<(ExactHealth, Hunger), SurvivalStorageError> {
        if world.get_entity(entity).is_err() {
            return Err(SurvivalStorageError::Dynamic(DynamicError::MissingEntity));
        }
        let prototype = world
            .get::<Prototype>(entity)
            .map(|prototype| prototype.0)
            .ok_or(SurvivalStorageError::MissingPrototype)?;
        defaults
            .values_for(prototype)
            .ok_or(SurvivalStorageError::MissingPrototypeDefault {
                prototype: prototype.0,
            })
    }

    /// 从调用方传入的 `SurvivalDefaults` 只读查询实体原型生存初值并初始化。
    pub fn initialize_from_defaults(
        &self,
        world: &mut World,
        entity: Entity,
        defaults: &SurvivalDefaults,
    ) -> Result<(), SurvivalStorageError> {
        let (health, hunger) = Self::default_values_for(world, entity, defaults)?;
        self.write_initial(world, entity, health, hunger)
    }

    /// 只读使用 World 中的 `SurvivalDefaults` 资源初始化实体。
    pub fn initialize_from_survival_defaults(
        &self,
        world: &mut World,
        entity: Entity,
    ) -> Result<(), SurvivalStorageError> {
        let (health, hunger) = {
            let defaults = world
                .get_resource::<SurvivalDefaults>()
                .ok_or(SurvivalStorageError::MissingSurvivalDefaults)?;
            Self::default_values_for(world, entity, defaults)?
        };
        self.write_initial(world, entity, health, hunger)
    }

    fn apply_damage_to_entity_checked(
        &self,
        world: &mut World,
        entity: Entity,
        amount: i32,
    ) -> Result<i32, SurvivalStorageError> {
        let health = self.read_health_unchecked_authority(world, entity)?.ok_or(
            SurvivalStorageError::Dynamic(DynamicError::MissingComponent {
                type_id: HEALTH_TYPE_ID,
            }),
        )?;
        let after = health.current.saturating_sub(amount);
        self.dynamic
            .write_field(
                world,
                entity,
                HEALTH_TYPE_ID,
                HEALTH_CURRENT_ID,
                FieldValue::I32(after),
            )
            .map_err(SurvivalStorageError::Dynamic)?;
        Ok(after)
    }

    /// 原子结算单个实体的伤害：只写一次 `current`，沿用整数饱和减法且不截到 0，
    /// 负血量保留。实体/组件缺失或 amount 非正时拒绝且不修改状态。
    pub fn apply_damage(
        &self,
        world: &mut World,
        entity: Entity,
        amount: i32,
    ) -> Result<i32, SurvivalStorageError> {
        ensure_exclusive_authority(world)?;
        validate_damage_amount(amount)?;
        self.apply_damage_to_entity_checked(world, entity, amount)
    }

    /// 按稳定 ID 原子结算单个主体伤害；主体缺失、重复身份或缺少生命组件时返回
    /// `Ok(None)`，不创建替代主体也不写入。
    pub fn apply_damage_to_stable(
        &self,
        world: &mut World,
        stable_id: u64,
        amount: i32,
    ) -> Result<Option<i32>, SurvivalStorageError> {
        ensure_exclusive_authority(world)?;
        validate_damage_amount(amount)?;
        if stable_id == 0 {
            return Err(SurvivalStorageError::InvalidStableEntityId(stable_id));
        }
        let Some(entity) = unique_stable_entities(world).get(&stable_id).copied() else {
            return Ok(None);
        };
        if self
            .read_health_unchecked_authority(world, entity)?
            .is_none()
        {
            return Ok(None);
        }
        self.apply_damage_to_entity_checked(world, entity, amount)
            .map(Some)
    }

    /// 原子结算一批按稳定 ID 定位的伤害请求。
    ///
    /// 所有请求先完成参数、主体与生命约束预检；同一主体的多请求按输入顺序累积
    /// 饱和减法，最后每个主体只写一次 `current`。任一写入失败会回滚先前已写主体。
    /// 缺失/重复身份/无生命组件的主体按输入去重后以稳定 ID 升序记入 `missing`。
    pub fn settle_damage_batch(
        &self,
        world: &mut World,
        requests: &[(u64, i32)],
    ) -> Result<DamageSettlement, SurvivalStorageError> {
        if requests.is_empty() {
            return Ok(DamageSettlement::default());
        }
        ensure_exclusive_authority(world)?;
        for &(stable_id, amount) in requests {
            if stable_id == 0 {
                return Err(SurvivalStorageError::InvalidStableEntityId(stable_id));
            }
            validate_damage_amount(amount)?;
        }
        let targets = unique_stable_entities(world);
        struct Working {
            entity: Entity,
            original: i32,
            current: i32,
        }
        let mut working: BTreeMap<u64, Working> = BTreeMap::new();
        let mut missing = BTreeSet::new();
        let mut applied = Vec::with_capacity(requests.len());
        for &(stable_id, amount) in requests {
            let Some(entity) = targets.get(&stable_id).copied() else {
                missing.insert(stable_id);
                continue;
            };
            let state = match working.entry(stable_id) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    match self.read_health_unchecked_authority(world, entity)? {
                        Some(health) => entry.insert(Working {
                            entity,
                            original: health.current,
                            current: health.current,
                        }),
                        None => {
                            missing.insert(stable_id);
                            continue;
                        }
                    }
                }
            };
            let before = state.current;
            let after = before.saturating_sub(amount);
            state.current = after;
            applied.push(DamageApplied {
                stable_id,
                entity,
                amount,
                before,
                after,
            });
        }
        let mut written: Vec<(Entity, i32)> = Vec::new();
        for state in working.values() {
            if state.current == state.original {
                continue;
            }
            if let Err(error) = self.dynamic.write_field(
                world,
                state.entity,
                HEALTH_TYPE_ID,
                HEALTH_CURRENT_ID,
                FieldValue::I32(state.current),
            ) {
                for &(entity, old) in written.iter().rev() {
                    let _ = self.dynamic.write_field(
                        world,
                        entity,
                        HEALTH_TYPE_ID,
                        HEALTH_CURRENT_ID,
                        FieldValue::I32(old),
                    );
                }
                return Err(SurvivalStorageError::Dynamic(error));
            }
            written.push((state.entity, state.original));
        }
        Ok(DamageSettlement {
            applied,
            missing: missing.into_iter().collect(),
        })
    }

    /// 从模拟 `engine:simulate` 阶段输出校验并原子结算全部饥饿伤害请求。
    pub fn settle_damage_requests(
        &self,
        world: &mut World,
        output: &HostRequestOutput,
    ) -> Result<DamageSettlement, SurvivalStorageError> {
        let requests: Vec<(u64, i32)> = output
            .simulate()
            .iter()
            .filter_map(super::host::damage_request)
            .collect();
        self.settle_damage_batch(world, &requests)
    }
}
