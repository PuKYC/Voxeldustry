//! 新生成角色的生存初值。存档恢复与复制直接使用各自的组件数据。

use std::collections::BTreeMap;

use bevy::prelude::*;
use game_engine::simulation::SimulationState;
use serde::{Deserialize, Serialize};

use crate::{
    privacy::{CoreRequiredPerception, ExactHealth},
    simulation_rules::{storage::DynamicSurvivalStorage, CompiledSurvivalHost},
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

    pub(crate) fn values_for(&self, prototype: PrototypeId) -> Option<(ExactHealth, Hunger)> {
        self.0.get(&prototype).copied()
    }
}

impl Default for SurvivalDefaults {
    fn default() -> Self {
        let hunger = Hunger::new(100, 100).expect("valid player hunger");
        Self::new([(PrototypeId(PROTOTYPE_PLAYER), 100, hunger)]).expect("valid player defaults")
    }
}

fn fail_host(world: &mut World, message: String) {
    error!("{message}");
    if let Some(mut state) = world.get_resource_mut::<SimulationState>() {
        state.fail_host(message);
    }
}

fn dynamic_storage(world: &mut World) -> Result<Option<DynamicSurvivalStorage>, String> {
    let existing = world.get_resource::<DynamicSurvivalStorage>().cloned();
    let dynamic_host = world
        .get_resource::<CompiledSurvivalHost>()
        .is_some_and(CompiledSurvivalHost::is_dynamic);
    if existing.is_none() && !dynamic_host {
        return Ok(None);
    }
    if let Some(storage) = existing {
        return Ok(Some(storage));
    }
    let host = world
        .get_resource::<CompiledSurvivalHost>()
        .cloned()
        .ok_or_else(|| "dynamic survival spawn missing CompiledSurvivalHost".to_string())?;
    match host.dynamic_storage(world) {
        Ok(storage) => {
            world.insert_resource(storage.clone());
            Ok(Some(storage))
        }
        Err(error) => Err(format!(
            "failed to bind dynamic survival storage for spawn: {error}"
        )),
    }
}

/// 只在确定生成后调用，保留原型已装配的生命、饥饿和隐私要求。
pub(crate) fn attach_survival_if_enabled(world: &mut World, entity: Entity) {
    let Some(prototype) = world.get::<Prototype>(entity).map(|prototype| prototype.0) else {
        return;
    };
    let Some((health, hunger)) = world
        .get_resource::<SurvivalDefaults>()
        .and_then(|defaults| defaults.values_for(prototype))
    else {
        return;
    };
    // 沿用 demo 的精确生命感知位；普通玩家只有 0b0001。
    let dynamic_host = world
        .get_resource::<CompiledSurvivalHost>()
        .is_some_and(CompiledSurvivalHost::is_dynamic);
    if dynamic_host || world.contains_resource::<DynamicSurvivalStorage>() {
        let storage = match dynamic_storage(world) {
            Ok(Some(storage)) => storage,
            Ok(None) => return,
            Err(error) => {
                fail_host(world, error);
                return;
            }
        };
        let existing_health = match storage.read_health(world, entity) {
            Ok(health) => health,
            Err(error) => {
                fail_host(
                    world,
                    format!("failed to read dynamic survival values during spawn: {error}"),
                );
                return;
            }
        };
        let existing_hunger = match storage.read_hunger(world, entity) {
            Ok(hunger) => hunger,
            Err(error) => {
                fail_host(
                    world,
                    format!("failed to read dynamic survival values during spawn: {error}"),
                );
                return;
            }
        };
        if existing_health.is_none() || existing_hunger.is_none() {
            let health = existing_health.unwrap_or(health);
            let hunger = existing_hunger.unwrap_or(hunger);
            if let Err(error) = storage.initialize(world, entity, health, hunger) {
                fail_host(
                    world,
                    format!("failed to initialize dynamic survival values during spawn: {error}"),
                );
                return;
            }
        }
        world
            .entity_mut(entity)
            .insert_if_new(CoreRequiredPerception::new(0b0100));
        return;
    }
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
    fn dynamic_host_initializes_storage_and_never_inserts_native_truth() {
        let host = CompiledSurvivalHost::dynamic_builtin().unwrap();
        let mut world = World::new();
        let storage = DynamicSurvivalStorage::bind(&mut world, &host).unwrap();
        world.insert_resource(host);
        world.insert_resource(storage.clone());
        let default_hunger = Hunger::new(3, 10).unwrap();
        let defaults = SurvivalDefaults::new([(PrototypeId(42), 5, default_hunger)]).unwrap();
        assert_eq!(
            defaults.values_for(PrototypeId(42)),
            Some((ExactHealth::full(5), default_hunger))
        );
        assert_eq!(defaults.values_for(PrototypeId(PROTOTYPE_PLAYER)), None);
        world.insert_resource(defaults);

        let unregistered = world.spawn(Prototype::new(PROTOTYPE_PLAYER)).id();
        attach_survival_if_enabled(&mut world, unregistered);
        assert!(storage
            .read_survival(&world, unregistered)
            .unwrap()
            .is_none());
        assert!(world.get::<CoreRequiredPerception>(unregistered).is_none());
        assert!(world.get::<ExactHealth>(unregistered).is_none());
        assert!(world.get::<Hunger>(unregistered).is_none());

        let existing = world
            .spawn((Prototype::new(42), CoreRequiredPerception::new(2)))
            .id();
        attach_survival_if_enabled(&mut world, existing);
        assert_eq!(world.get::<CoreRequiredPerception>(existing).unwrap().0, 2);
        assert!(world.get::<ExactHealth>(existing).is_none());
        assert!(world.get::<Hunger>(existing).is_none());
        assert_eq!(
            storage.read_survival(&world, existing).unwrap(),
            Some((ExactHealth::full(5), default_hunger))
        );

        storage
            .write_hunger_values(&mut world, existing, 0, 10)
            .unwrap();
        attach_survival_if_enabled(&mut world, existing);
        let (health, hunger) = storage.read_survival(&world, existing).unwrap().unwrap();
        assert_eq!(health, ExactHealth::full(5));
        assert_eq!(hunger.current(), 0);
        assert!(world.get::<ExactHealth>(existing).is_none());
        assert!(world.get::<Hunger>(existing).is_none());

        let fresh = world.spawn(Prototype::new(42)).id();
        attach_survival_if_enabled(&mut world, fresh);
        assert_eq!(
            storage.read_survival(&world, fresh).unwrap(),
            Some((ExactHealth::full(5), default_hunger))
        );
        assert!(world.get::<ExactHealth>(fresh).is_none());
        assert!(world.get::<Hunger>(fresh).is_none());
        let required = world.get::<CoreRequiredPerception>(fresh).unwrap();
        assert!(!game_engine::perception::perception_allows(
            crate::privacy::PerceptionMask(0b0001),
            required.0,
        ));
    }

    #[test]
    fn failed_dynamic_spawn_fails_host_and_preserves_first_fault() {
        use game_engine::simulation::RuntimeFault;

        let host = CompiledSurvivalHost::dynamic_builtin().unwrap();
        let mut world = World::new();
        let storage = DynamicSurvivalStorage::bind(&mut world, &host).unwrap();
        world.insert_resource(host);
        world.insert_resource(storage.clone());
        let default_hunger = Hunger::new(3, 10).unwrap();
        world.insert_resource(
            SurvivalDefaults::new([(PrototypeId(42), 5, default_hunger)]).unwrap(),
        );
        world.insert_resource(SimulationState::default());

        // 制造原生/动态双权威冲突，使应当初始化的出生失败并报告宿主故障。
        let conflict = world.spawn(ExactHealth::full(1)).id();
        let entity = world.spawn(Prototype::new(42)).id();
        attach_survival_if_enabled(&mut world, entity);

        let first = world
            .resource::<SimulationState>()
            .fault()
            .cloned()
            .expect("动态出生初始化失败必须触发宿主故障");
        let RuntimeFault::Host(message) = &first else {
            panic!("expected RuntimeFault::Host, got {first:?}");
        };
        assert!(
            message.contains("failed to read dynamic survival values during spawn"),
            "{message}"
        );
        world
            .resource_mut::<SimulationState>()
            .fail_host("second host error");
        assert_eq!(
            world.resource::<SimulationState>().fault(),
            Some(&first),
            "后续宿主故障不得覆盖首个故障"
        );
        assert!(!world.resource_mut::<SimulationState>().resume());
        assert!(world.get::<ExactHealth>(entity).is_none());
        assert!(world.get::<Hunger>(entity).is_none());
        world.despawn(conflict);
        assert!(storage.read_survival(&world, entity).unwrap().is_none());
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
