//! 新生成角色的生存初值。存档恢复与复制直接使用各自的组件数据。

use std::collections::BTreeMap;

use bevy::prelude::*;
use serde::{Deserialize, Serialize};

use crate::{
    privacy::{CoreRequiredPerception, ExactHealth},
    static_data::prototype::{Prototype, PrototypeId, PROTOTYPE_PLAYER},
};

#[derive(Component, Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "HungerData")]
pub struct Hunger {
    current: i32,
    max: i32,
}

#[derive(Deserialize)]
struct HungerData {
    current: i32,
    max: i32,
}

impl TryFrom<HungerData> for Hunger {
    type Error = &'static str;

    fn try_from(data: HungerData) -> Result<Self, Self::Error> {
        Self::new(data.current, data.max)
    }
}

impl Hunger {
    pub fn new(current: i32, max: i32) -> Result<Self, &'static str> {
        if max <= 0 {
            return Err("hunger max must be positive");
        }
        if !(0..=max).contains(&current) {
            return Err("hunger current must be in 0..=max");
        }
        Ok(Self { current, max })
    }

    pub fn current(&self) -> i32 {
        self.current
    }

    pub fn max(&self) -> i32 {
        self.max
    }

    pub fn set_current(&mut self, value: i32) {
        self.current = value.clamp(0, self.max);
    }

    pub fn consume(&mut self, amount: i32) {
        self.set_current(self.current.saturating_sub(amount.max(0)));
    }
}

/// 建档时一次性校验。未登记的原型不参与生存；未安装资源时全部关闭。
#[derive(Resource)]
pub struct SurvivalDefaults(BTreeMap<PrototypeId, (ExactHealth, Hunger)>);

impl SurvivalDefaults {
    pub fn new(
        templates: impl IntoIterator<Item = (PrototypeId, i32, Hunger)>,
    ) -> Result<Self, &'static str> {
        let mut defaults = BTreeMap::new();
        for (prototype, health_max, hunger) in templates {
            if health_max <= 0 {
                return Err("health max must be positive");
            }
            let values = (ExactHealth::full(health_max), hunger);
            if defaults.insert(prototype, values).is_some() {
                return Err("duplicate survival prototype");
            }
        }
        Ok(Self(defaults))
    }
}

impl Default for SurvivalDefaults {
    fn default() -> Self {
        let hunger = Hunger::new(100, 100).expect("valid player hunger");
        Self::new([(PrototypeId(PROTOTYPE_PLAYER), 100, hunger)]).expect("valid player defaults")
    }
}

/// 只在确定生成后调用，保留原型已装配的生命、饥饿和隐私要求。
pub(crate) fn attach_survival_if_enabled(world: &mut World, entity: Entity) {
    let Some(defaults) = world.get_resource::<SurvivalDefaults>() else {
        return;
    };
    let Some(prototype) = world.get::<Prototype>(entity) else {
        return;
    };
    let Some(&(health, hunger)) = defaults.0.get(&prototype.0) else {
        return;
    };
    // 沿用 demo 的精确生命感知位；普通玩家只有 0b0001。
    world
        .entity_mut(entity)
        .insert_if_new((CoreRequiredPerception::new(0b0100), health, hunger));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn construction_and_decode_reject_invalid_values() {
        for (current, max) in [(0, 0), (0, -1), (-1, 10), (11, 10)] {
            assert!(Hunger::new(current, max).is_err());
            let data = serde_json::json!({ "current": current, "max": max });
            assert!(serde_json::from_value::<Hunger>(data).is_err());
        }
        for current in [0, 10] {
            let hunger = Hunger::new(current, 10).unwrap();
            let data = serde_json::to_value(hunger).unwrap();
            assert_eq!(serde_json::from_value::<Hunger>(data).unwrap(), hunger);
        }
    }

    #[test]
    fn changes_clamp_and_consumption_never_increases_hunger() {
        let mut hunger = Hunger::new(5, 10).unwrap();
        hunger.consume(i32::MIN);
        assert_eq!(hunger.current(), 5);
        hunger.consume(i32::MAX);
        assert_eq!(hunger.current(), 0);
        hunger.set_current(i32::MAX);
        assert_eq!(hunger.current(), hunger.max());
        hunger.set_current(i32::MIN);
        assert_eq!(hunger.current(), 0);
    }

    #[test]
    fn templates_require_positive_health_and_unique_prototypes() {
        let id = PrototypeId(PROTOTYPE_PLAYER);
        let hunger = Hunger::new(3, 10).unwrap();
        assert!(SurvivalDefaults::new([(id, 0, hunger)]).is_err());
        let entry = (id, 5, hunger);
        assert!(SurvivalDefaults::new([entry, entry]).is_err());
    }

    #[test]
    fn only_selected_spawns_get_independent_defaults() {
        let mut world = World::new();
        let player = world.spawn(Prototype::new(PROTOTYPE_PLAYER)).id();
        attach_survival_if_enabled(&mut world, player);
        assert!(world.get::<ExactHealth>(player).is_none());
        assert!(world.get::<Hunger>(player).is_none());

        let hunger = Hunger::new(3, 10).unwrap();
        world.insert_resource(SurvivalDefaults::new([(PrototypeId(42), 5, hunger)]).unwrap());
        attach_survival_if_enabled(&mut world, player);
        assert!(world.get::<Hunger>(player).is_none());
        let wounded = ExactHealth {
            current: -1,
            max: 8,
        };
        let first = world
            .spawn((Prototype::new(42), wounded, CoreRequiredPerception::new(2)))
            .id();
        attach_survival_if_enabled(&mut world, first);
        world.get_mut::<Hunger>(first).unwrap().set_current(0);
        attach_survival_if_enabled(&mut world, first);
        assert_eq!(world.get::<ExactHealth>(first), Some(&wounded));
        assert_eq!(world.get::<CoreRequiredPerception>(first).unwrap().0, 2);
        assert_eq!(world.get::<Hunger>(first).unwrap().current(), 0);

        let second = world.spawn(Prototype::new(42)).id();
        attach_survival_if_enabled(&mut world, second);
        assert_eq!(
            world.get::<ExactHealth>(second),
            Some(&ExactHealth::full(5))
        );
        assert_eq!(world.get::<Hunger>(second), Some(&hunger));
        let required = world.get::<CoreRequiredPerception>(second).unwrap();
        assert!(!game_engine::perception::perception_allows(
            crate::privacy::PerceptionMask(0b0001),
            required.0,
        ));
    }
}
