//! `ExactHealth` 与 `Hunger` 的原生只读绑定（RFC §7.4 首切片）。
//!
//! 本文件只属于独立的 [`super`] 新规则模块，不接入旧规则执行器。权威值仍只住在
//! 原组件中；这里仅导出稳定逻辑名、存在性与借用式只读访问器，供后续新规则接入
//! 读取旧存储，不保存副本、不写 World，也不新增执行器。

use bevy::prelude::{Entity, World};
use game_engine::definition::FieldId;

use crate::{gameplay::survival::Hunger, privacy::ExactHealth};

pub const HEALTH_COMPONENT: &str = "core:health";
pub const HEALTH_CURRENT: &str = "core:health.current";
pub const HEALTH_MAX: &str = "core:health.max";
pub const HUNGER_COMPONENT: &str = "core:hunger";
pub const HUNGER_CURRENT: &str = "core:hunger.current";
pub const HUNGER_MAX: &str = "core:hunger.max";

/// 组件内字段 ID（各组件独立编号，与可信声明暴露的 `current` / `max` 对齐）。
pub const HEALTH_CURRENT_ID: FieldId = FieldId::new(1);
pub const HEALTH_MAX_ID: FieldId = FieldId::new(2);
pub const HUNGER_CURRENT_ID: FieldId = FieldId::new(1);
pub const HUNGER_MAX_ID: FieldId = FieldId::new(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SurvivalComponent {
    Health,
    Hunger,
}

impl SurvivalComponent {
    pub const ALL: [Self; 2] = [Self::Health, Self::Hunger];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Health => HEALTH_COMPONENT,
            Self::Hunger => HUNGER_COMPONENT,
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            HEALTH_COMPONENT => Some(Self::Health),
            HUNGER_COMPONENT => Some(Self::Hunger),
            _ => None,
        }
    }

    pub const fn fields(self) -> &'static [SurvivalField] {
        match self {
            Self::Health => &[SurvivalField::HealthCurrent, SurvivalField::HealthMax],
            Self::Hunger => &[SurvivalField::HungerCurrent, SurvivalField::HungerMax],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SurvivalField {
    HealthCurrent,
    HealthMax,
    HungerCurrent,
    HungerMax,
}

impl SurvivalField {
    pub const ALL: [Self; 4] = [
        Self::HealthCurrent,
        Self::HealthMax,
        Self::HungerCurrent,
        Self::HungerMax,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::HealthCurrent => HEALTH_CURRENT,
            Self::HealthMax => HEALTH_MAX,
            Self::HungerCurrent => HUNGER_CURRENT,
            Self::HungerMax => HUNGER_MAX,
        }
    }

    pub const fn component(self) -> SurvivalComponent {
        match self {
            Self::HealthCurrent | Self::HealthMax => SurvivalComponent::Health,
            Self::HungerCurrent | Self::HungerMax => SurvivalComponent::Hunger,
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            HEALTH_CURRENT => Some(Self::HealthCurrent),
            HEALTH_MAX => Some(Self::HealthMax),
            HUNGER_CURRENT => Some(Self::HungerCurrent),
            HUNGER_MAX => Some(Self::HungerMax),
            _ => None,
        }
    }

    /// 组件内字段 ID。
    #[must_use]
    pub const fn field_id(self) -> FieldId {
        match self {
            Self::HealthCurrent | Self::HungerCurrent => FieldId::new(1),
            Self::HealthMax | Self::HungerMax => FieldId::new(2),
        }
    }
}

/// 借用组件值的只读视图；字段缺组件时返回 `None`，不把缺失伪装成 0。
#[derive(Clone, Copy, Debug, Default)]
pub struct SurvivalFields<'a> {
    health: Option<&'a ExactHealth>,
    hunger: Option<&'a Hunger>,
}

impl<'a> SurvivalFields<'a> {
    pub const fn new(health: Option<&'a ExactHealth>, hunger: Option<&'a Hunger>) -> Self {
        Self { health, hunger }
    }

    pub fn from_world(world: &'a World, entity: Entity) -> Self {
        Self::new(
            world.get::<ExactHealth>(entity),
            world.get::<Hunger>(entity),
        )
    }

    pub const fn contains(self, component: SurvivalComponent) -> bool {
        match component {
            SurvivalComponent::Health => self.health.is_some(),
            SurvivalComponent::Hunger => self.hunger.is_some(),
        }
    }

    pub const fn has_health(self) -> bool {
        self.health.is_some()
    }

    pub const fn has_hunger(self) -> bool {
        self.hunger.is_some()
    }

    /// 按稳定字段读取原生值；负生命和饥饿边界值保持原样。
    pub fn read(self, field: SurvivalField) -> Option<i32> {
        match field {
            SurvivalField::HealthCurrent => self.health.map(|health| health.current),
            SurvivalField::HealthMax => self.health.map(|health| health.max),
            SurvivalField::HungerCurrent => self.hunger.map(Hunger::current),
            SurvivalField::HungerMax => self.hunger.map(Hunger::max),
        }
    }

    pub fn health_current(self) -> Option<i32> {
        self.read(SurvivalField::HealthCurrent)
    }

    pub fn health_max(self) -> Option<i32> {
        self.read(SurvivalField::HealthMax)
    }

    pub fn hunger_current(self) -> Option<i32> {
        self.read(SurvivalField::HungerCurrent)
    }

    pub fn hunger_max(self) -> Option<i32> {
        self.read(SurvivalField::HungerMax)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_names_round_trip() {
        assert_eq!(HEALTH_COMPONENT, "core:health");
        assert_eq!(HEALTH_CURRENT, "core:health.current");
        assert_eq!(HEALTH_MAX, "core:health.max");
        assert_eq!(HUNGER_COMPONENT, "core:hunger");
        assert_eq!(HUNGER_CURRENT, "core:hunger.current");
        assert_eq!(HUNGER_MAX, "core:hunger.max");
        for component in SurvivalComponent::ALL {
            assert_eq!(
                SurvivalComponent::from_name(component.name()),
                Some(component)
            );
            for field in component.fields() {
                assert_eq!(field.component(), component);
                assert_eq!(SurvivalField::from_name(field.name()), Some(*field));
            }
        }
        assert_eq!(
            SurvivalField::ALL
                .into_iter()
                .filter(|field| field.component() == SurvivalComponent::Health)
                .count(),
            2
        );
        assert!(SurvivalField::from_name("core:health.missing").is_none());
        assert!(SurvivalComponent::from_name("core:missing").is_none());
    }

    #[test]
    fn missing_and_partial_components_remain_distinct() {
        let mut world = World::new();
        let empty = world.spawn_empty().id();
        let fields = SurvivalFields::from_world(&world, empty);
        assert!(!fields.contains(SurvivalComponent::Health));
        assert!(!fields.contains(SurvivalComponent::Hunger));
        for field in SurvivalField::ALL {
            assert_eq!(fields.read(field), None);
        }

        let health_only = world.spawn(ExactHealth { current: 1, max: 5 }).id();
        let fields = SurvivalFields::from_world(&world, health_only);
        assert!(fields.has_health());
        assert!(!fields.has_hunger());
        assert_eq!(fields.health_current(), Some(1));
        assert_eq!(fields.health_max(), Some(5));
        assert_eq!(fields.hunger_current(), None);
        assert_eq!(fields.hunger_max(), None);

        let hunger_only = world.spawn(Hunger::new(2, 7).unwrap()).id();
        let fields = SurvivalFields::from_world(&world, hunger_only);
        assert!(!fields.has_health());
        assert!(fields.has_hunger());
        assert_eq!(fields.health_current(), None);
        assert_eq!(fields.health_max(), None);
        assert_eq!(fields.hunger_current(), Some(2));
        assert_eq!(fields.hunger_max(), Some(7));
    }

    #[test]
    fn negative_health_and_hunger_bounds_keep_actual_semantics() {
        let wounded = ExactHealth {
            current: -7,
            max: 10,
        };
        let starving = Hunger::new(0, 10).unwrap();
        let fields = SurvivalFields::new(Some(&wounded), Some(&starving));
        assert_eq!(fields.health_current(), Some(-7));
        assert_eq!(fields.health_max(), Some(10));
        assert_eq!(fields.hunger_current(), Some(0));
        assert_eq!(fields.hunger_max(), Some(10));

        let full = Hunger::new(10, 10).unwrap();
        let one = Hunger::new(1, 1).unwrap();
        assert_eq!(
            SurvivalFields::new(None, Some(&full)).read(SurvivalField::HungerCurrent),
            Some(10)
        );
        assert_eq!(
            SurvivalFields::new(None, Some(&one)).read(SurvivalField::HungerCurrent),
            Some(1)
        );
        assert_eq!(
            SurvivalFields::new(None, Some(&one)).read(SurvivalField::HungerMax),
            Some(1)
        );
    }
}
