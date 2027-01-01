//! RFC §7.4 动态生命/饥饿宿主模式独立验收。
//!
//! 动态声明与原生模式使用相同组件 ID、稳定类型号、字段、版本、受众与规则 JSONC，
//! 但真值只住在 `DynamicWorld`；测试覆盖模式检测、双权威拒绝、初始化、约束校验、
//! 负血量伤害、缺失主体处理以及动态规则经原子伤害结算后的请求轨迹。

use bevy::prelude::*;
use game_core::app::CoreGameBuilder;
use game_core::gameplay::{Hunger, SurvivalDefaults};
use game_core::privacy::ExactHealth;
use game_core::simulation_rules::storage::{
    compile_dynamic_survival_simulation, is_dynamic_survival_definition,
    is_dynamic_survival_simulation, DamageSettlement, DynamicSurvivalStorage, SurvivalField,
    SurvivalStorageError,
};
use game_core::simulation_rules::{
    CompiledSurvivalHost, DEATH_RULE_ID, GAMEPLAY_DAMAGE_OP, GAMEPLAY_DEATH_OP, HEALTH_COMPONENT,
    HEALTH_CURRENT_ID, HEALTH_MAX_ID, HEALTH_TYPE_ID, HUNGER_COMPONENT, HUNGER_CURRENT_ID,
    HUNGER_MAX_ID, HUNGER_TYPE_ID, STARVATION_RULE_ID, SURVIVAL_SCHEMA_VERSION,
};
use game_core::static_data::prototype::{Prototype, PrototypeId};
use game_engine::definition::{Access, Audience, ConditionPlan, ValueExpr, ValueType};
use game_engine::dynamic::DynamicError;
use game_engine::identity::StableEntityId;
use game_engine::simulation::{self, state as sim_state};

#[test]
fn dynamic_builtin_reuses_same_ids_fields_version_audience_and_rules() {
    let native = CompiledSurvivalHost::builtin().unwrap();
    let dynamic = CompiledSurvivalHost::dynamic_builtin().unwrap();
    assert!(!native.is_dynamic());
    assert!(dynamic.is_dynamic());
    assert!(is_dynamic_survival_simulation(dynamic.simulation()));
    assert!(!is_dynamic_survival_simulation(native.simulation()));
    assert!(is_dynamic_survival_definition(
        dynamic.simulation().definition()
    ));

    let definition = dynamic.simulation().definition();
    for (component_id, type_id, current_id, max_id, audience) in [
        (
            HEALTH_COMPONENT,
            HEALTH_TYPE_ID,
            HEALTH_CURRENT_ID,
            HEALTH_MAX_ID,
            Audience::ServerOnly,
        ),
        (
            HUNGER_COMPONENT,
            HUNGER_TYPE_ID,
            HUNGER_CURRENT_ID,
            HUNGER_MAX_ID,
            Audience::Owner,
        ),
    ] {
        let component = definition.component(component_id).unwrap();
        assert_eq!(component.type_id, type_id);
        assert_eq!(component.version, SURVIVAL_SCHEMA_VERSION);
        assert!(component.persist);
        assert_eq!(component.access, Access::ReadWrite);
        assert!(component.binding.is_none());
        assert_eq!(component.fields.len(), 2);
        for (name, id) in [("current", current_id), ("max", max_id)] {
            let field = component.field(name).unwrap();
            assert_eq!(field.id, id);
            assert_eq!(field.value_type, ValueType::I32);
            assert_eq!(field.audience, audience);
        }
    }

    // 动态组件不保留原生绑定，运行时只按动态字节布局访问。
    assert_eq!(dynamic.simulation().native_registry().specs().count(), 0);
    // 规则仍来自原始可信 core JSONC，逐条与原生宿主一致。
    let native_rules = native.simulation().rules();
    assert_eq!(dynamic.simulation().rules().len(), native_rules.len());
    for rule in dynamic.simulation().rules().rules() {
        let mut expected = native_rules.rule(&rule.id).unwrap().clone();
        // 动态存储的字段地址携带写入权限与饥饿下限，原生只读地址无此元数据。
        let [ConditionPlan::Lte {
            left: ValueExpr::Field(field),
            ..
        }] = expected.when.as_mut_slice()
        else {
            panic!("生存规则应按当前值判断");
        };
        assert_eq!(field.access, Access::ReadOnly);
        assert_eq!(field.min, None);
        field.access = Access::ReadWrite;
        if field.component == HUNGER_COMPONENT {
            field.min = Some(0);
        }
        assert_eq!(rule, &expected);
    }
    assert!(dynamic
        .simulation()
        .rules()
        .rule(STARVATION_RULE_ID)
        .is_some());
    assert!(dynamic.simulation().rules().rule(DEATH_RULE_ID).is_some());
    assert_ne!(
        dynamic.simulation().simulation_identity_bytes(),
        native.simulation().simulation_identity_bytes(),
        "动态存储切换应改变冻结定义身份"
    );

    let direct = compile_dynamic_survival_simulation().unwrap();
    assert_eq!(
        direct.simulation_identity_bytes(),
        dynamic.simulation().simulation_identity_bytes()
    );
    assert_eq!(direct.definition(), dynamic.simulation().definition());
    assert_eq!(direct.rules(), dynamic.simulation().rules());
}

#[test]
fn bind_rejects_native_host_and_dual_authority_in_same_world() {
    let native = CompiledSurvivalHost::builtin().unwrap();
    let dynamic = CompiledSurvivalHost::dynamic_builtin().unwrap();

    let mut world = World::new();
    assert!(matches!(
        DynamicSurvivalStorage::bind(&mut world, &native),
        Err(SurvivalStorageError::NotDynamicHost)
    ));

    // 动态宿主不能绑定到已有原生生存组件的 World。
    let mut native_world = World::new();
    native_world.spawn((ExactHealth::full(5), Hunger::new(1, 10).unwrap()));
    assert!(matches!(
        DynamicSurvivalStorage::bind(&mut native_world, &dynamic),
        Err(SurvivalStorageError::NativeAuthorityConflict)
    ));

    // 绑定后若又插入原生组件，后续读写/伤害也必须拒绝，不能双写。
    let mut world = World::new();
    let storage = DynamicSurvivalStorage::bind(&mut world, &dynamic).unwrap();
    let _again = DynamicSurvivalStorage::bind(&mut world, &dynamic).unwrap();
    let entity = world.spawn(StableEntityId(1)).id();
    storage
        .initialize(
            &mut world,
            entity,
            ExactHealth::full(5),
            Hunger::new(2, 10).unwrap(),
        )
        .unwrap();
    world.entity_mut(entity).insert(ExactHealth::full(1));
    assert!(matches!(
        storage.read_health(&world, entity),
        Err(SurvivalStorageError::NativeAuthorityConflict)
    ));
    assert!(matches!(
        storage.apply_damage(&mut world, entity, 1),
        Err(SurvivalStorageError::NativeAuthorityConflict)
    ));
    world.entity_mut(entity).remove::<ExactHealth>();
    assert_eq!(
        storage
            .read_health(&world, entity)
            .unwrap()
            .unwrap()
            .current,
        5,
        "冲突被拒绝时不得产生部分动态写入"
    );
}

#[test]
fn initialization_supports_defaults_resource_and_explicit_values_with_constraints() {
    let host = CompiledSurvivalHost::dynamic_builtin().unwrap();
    let mut world = World::new();
    let storage = DynamicSurvivalStorage::bind(&mut world, &host).unwrap();

    let entity = world.spawn((StableEntityId(7), Prototype::new(7))).id();
    let defaults =
        SurvivalDefaults::new([(PrototypeId(7), 10, Hunger::new(3, 10).unwrap())]).unwrap();
    storage
        .initialize_from_defaults(&mut world, entity, &defaults)
        .unwrap();
    assert_eq!(
        storage.read_health(&world, entity).unwrap(),
        Some(ExactHealth {
            current: 10,
            max: 10
        })
    );
    assert_eq!(
        storage
            .read_hunger(&world, entity)
            .unwrap()
            .map(|hunger| (hunger.current(), hunger.max())),
        Some((3, 10))
    );
    assert!(world.get::<ExactHealth>(entity).is_none());
    assert!(world.get::<Hunger>(entity).is_none());

    // 传入的默认表在提取后仍完整保留，可继续初始化其它实体。
    let second = world.spawn((StableEntityId(8), Prototype::new(7))).id();
    storage
        .initialize_from_defaults(&mut world, second, &defaults)
        .unwrap();
    assert_eq!(
        storage.read_health(&world, second).unwrap(),
        storage.read_health(&world, entity).unwrap()
    );

    // World 资源形式同样可用，并在失败/成功后恢复资源。
    world.insert_resource(
        SurvivalDefaults::new([(PrototypeId(7), 6, Hunger::new(1, 5).unwrap())]).unwrap(),
    );
    let third = world.spawn((StableEntityId(9), Prototype::new(7))).id();
    storage
        .initialize_from_survival_defaults(&mut world, third)
        .unwrap();
    assert!(world.contains_resource::<SurvivalDefaults>());
    assert_eq!(
        storage.read_health(&world, third).unwrap(),
        Some(ExactHealth { current: 6, max: 6 })
    );
    assert_eq!(
        storage
            .read_hunger(&world, third)
            .unwrap()
            .map(|hunger| (hunger.current(), hunger.max())),
        Some((1, 5))
    );
    world.remove_resource::<SurvivalDefaults>();
    assert!(matches!(
        storage.initialize_from_survival_defaults(&mut world, third),
        Err(SurvivalStorageError::MissingSurvivalDefaults)
    ));

    // 缺少原型、默认项或实体时返回结构化错误，且不创建动态组件。
    let no_prototype = world.spawn_empty().id();
    assert!(matches!(
        storage.initialize_from_defaults(&mut world, no_prototype, &defaults),
        Err(SurvivalStorageError::MissingPrototype)
    ));
    let unknown = world.spawn(Prototype::new(99)).id();
    assert!(matches!(
        storage.initialize_from_defaults(&mut world, unknown, &defaults),
        Err(SurvivalStorageError::MissingPrototypeDefault { prototype: 99 })
    ));
    let gone = world.spawn_empty().id();
    world.despawn(gone);
    assert!(matches!(
        storage.initialize(
            &mut world,
            gone,
            ExactHealth::full(1),
            Hunger::new(0, 1).unwrap()
        ),
        Err(SurvivalStorageError::Dynamic(DynamicError::MissingEntity))
    ));

    // 显式值初始化保留负血量。
    let wounded = world.spawn(StableEntityId(10)).id();
    storage
        .initialize(
            &mut world,
            wounded,
            ExactHealth {
                current: -4,
                max: 10,
            },
            Hunger::new(4, 10).unwrap(),
        )
        .unwrap();
    assert_eq!(
        storage.read_health(&world, wounded).unwrap(),
        Some(ExactHealth {
            current: -4,
            max: 10
        })
    );

    // 非法初值整次拒绝：不留下半初始化组件。
    let rejected = world.spawn(StableEntityId(11)).id();
    assert!(matches!(
        storage.initialize(
            &mut world,
            rejected,
            ExactHealth { current: 1, max: 0 },
            Hunger::new(1, 10).unwrap()
        ),
        Err(SurvivalStorageError::InvalidHealth { .. })
    ));
    assert!(storage.read_health(&world, rejected).unwrap().is_none());
    assert!(storage.read_hunger(&world, rejected).unwrap().is_none());

    // 字段级与跨字段约束都校验，失败不改已有值。
    assert!(matches!(
        storage.write_health_values(&mut world, wounded, 1, 0),
        Err(SurvivalStorageError::InvalidHealth { .. })
    ));
    assert!(matches!(
        storage.write_hunger_values(&mut world, wounded, -1, 10),
        Err(SurvivalStorageError::InvalidHunger { .. })
    ));
    assert!(matches!(
        storage.write_hunger_values(&mut world, wounded, 11, 10),
        Err(SurvivalStorageError::InvalidHunger { .. })
    ));
    assert!(matches!(
        storage.write_hunger_values(&mut world, wounded, 4, 0),
        Err(SurvivalStorageError::InvalidHunger { .. })
    ));
    assert!(matches!(
        storage.write_field(&mut world, wounded, SurvivalField::HungerCurrent, 11),
        Err(SurvivalStorageError::InvalidHunger { .. })
    ));
    assert!(matches!(
        storage.write_field(&mut world, wounded, SurvivalField::HealthMax, 0),
        Err(SurvivalStorageError::InvalidHealth { .. })
    ));
    assert_eq!(
        storage
            .read_hunger(&world, wounded)
            .unwrap()
            .unwrap()
            .current(),
        4
    );
    storage
        .write_field(&mut world, wounded, SurvivalField::HealthCurrent, -99)
        .unwrap();
    assert_eq!(
        storage
            .read_field(&world, wounded, SurvivalField::HealthCurrent)
            .unwrap(),
        Some(-99)
    );
    storage
        .write_hunger_values(&mut world, wounded, 10, 10)
        .unwrap();
    assert_eq!(
        storage
            .read_field(&world, wounded, SurvivalField::HungerMax)
            .unwrap(),
        Some(10)
    );
    assert_eq!(
        storage
            .read_survival(&world, wounded)
            .unwrap()
            .map(|(health, hunger)| (health.current, hunger.current())),
        Some((-99, 10))
    );
    assert!(storage.read_survival(&world, entity).unwrap().is_some());
    assert!(storage.read_survival(&world, rejected).unwrap().is_none());
}

#[test]
fn atomic_damage_preserves_negative_health_and_skips_missing_subjects() {
    let host = CompiledSurvivalHost::dynamic_builtin().unwrap();
    let mut world = World::new();
    let storage = DynamicSurvivalStorage::bind(&mut world, &host).unwrap();
    let target = world.spawn(StableEntityId(42)).id();
    storage
        .initialize(
            &mut world,
            target,
            ExactHealth {
                current: 2,
                max: 10,
            },
            Hunger::new(0, 10).unwrap(),
        )
        .unwrap();

    assert_eq!(storage.apply_damage(&mut world, target, 5).unwrap(), -3);
    assert_eq!(
        storage.read_health(&world, target).unwrap().unwrap(),
        ExactHealth {
            current: -3,
            max: 10
        },
        "伤害使用饱和减法，不得把负血量截到 0"
    );
    assert_eq!(
        storage.apply_damage(&mut world, target, i32::MAX).unwrap(),
        i32::MIN
    );
    assert_eq!(
        storage
            .read_health(&world, target)
            .unwrap()
            .unwrap()
            .current,
        i32::MIN
    );
    for amount in [0, -1, i32::MIN] {
        assert!(matches!(
            storage.apply_damage(&mut world, target, amount),
            Err(SurvivalStorageError::InvalidDamageAmount { .. })
        ));
    }
    assert_eq!(
        storage
            .read_health(&world, target)
            .unwrap()
            .unwrap()
            .current,
        i32::MIN
    );

    storage
        .write_health(
            &mut world,
            target,
            ExactHealth {
                current: 2,
                max: 10,
            },
        )
        .unwrap();
    let settlement: DamageSettlement = storage
        .settle_damage_batch(&mut world, &[(42, 1), (999, 4), (42, 2)])
        .unwrap();
    assert_eq!(settlement.missing(), &[999]);
    assert_eq!(settlement.applied().len(), 2);
    assert_eq!(
        settlement.applied()[0],
        game_core::simulation_rules::storage::DamageApplied {
            stable_id: 42,
            entity: target,
            amount: 1,
            before: 2,
            after: 1,
        }
    );
    assert_eq!(settlement.applied()[1].before, 1);
    assert_eq!(settlement.applied()[1].after, -1);
    assert_eq!(
        storage
            .read_health(&world, target)
            .unwrap()
            .unwrap()
            .current,
        -1
    );
    assert_eq!(
        storage.apply_damage_to_stable(&mut world, 42, 5).unwrap(),
        Some(-6)
    );
    assert_eq!(
        storage.apply_damage_to_stable(&mut world, 999, 1).unwrap(),
        None
    );

    // 有实体但缺生命组件、身份重复或缺失都不写入、不报错崩溃。
    let bare = world.spawn(StableEntityId(55)).id();
    let duplicate_a = world.spawn(StableEntityId(66)).id();
    let duplicate_b = world.spawn(StableEntityId(66)).id();
    assert_eq!(
        storage.apply_damage_to_stable(&mut world, 55, 1).unwrap(),
        None
    );
    assert!(matches!(
        storage.apply_damage(&mut world, bare, 1),
        Err(SurvivalStorageError::Dynamic(
            DynamicError::MissingComponent { .. }
        ))
    ));
    let missing = storage
        .settle_damage_batch(&mut world, &[(55, 1), (66, 1), (77, 1)])
        .unwrap();
    assert!(missing.applied().is_empty());
    assert_eq!(missing.missing(), &[55, 66, 77]);
    assert!(matches!(
        storage.settle_damage_batch(&mut world, &[(0, 1)]),
        Err(SurvivalStorageError::InvalidStableEntityId(0))
    ));
    assert!(world.get_entity(duplicate_a).is_ok());
    assert!(world.get_entity(duplicate_b).is_ok());
}

#[test]
fn dynamic_rules_settle_lethal_damage_and_emit_death_same_tick() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    let host = CompiledSurvivalHost::dynamic_builtin().unwrap();
    app.insert_resource(host);
    CoreGameBuilder::default()
        .profile(&["death"])
        .prepare()
        .unwrap()
        .install(&mut app);
    let storage = app.world().resource::<DynamicSurvivalStorage>().clone();

    let entity = app.world_mut().spawn(StableEntityId(42)).id();
    storage
        .initialize(
            app.world_mut(),
            entity,
            ExactHealth { current: 1, max: 1 },
            Hunger::new(0, 10).unwrap(),
        )
        .unwrap();

    for tick in 1..=60 {
        app.world_mut().run_schedule(FixedUpdate);
        let state = sim_state(app.world()).unwrap();
        assert_eq!(state.tick(), tick);
        assert!(state.fault().is_none(), "tick {tick}: {:?}", state.fault());
        assert!(simulation::requests(app.world())
            .unwrap()
            .simulate()
            .is_empty());
        assert_eq!(
            storage
                .read_health(app.world(), entity)
                .unwrap()
                .unwrap()
                .current,
            1
        );
    }

    app.world_mut().run_schedule(FixedUpdate);
    let state = sim_state(app.world()).unwrap();
    assert_eq!(state.tick(), 61);
    assert!(state.fault().is_none(), "{:?}", state.fault());
    assert!(
        app.world().get_entity(entity).is_err(),
        "无 Actor 的死亡主体应在同一步清理"
    );
    let output = simulation::requests(app.world()).unwrap();
    assert_eq!(output.simulate().len(), 1);
    assert_eq!(output.simulate()[0].rule_id, STARVATION_RULE_ID);
    assert_eq!(output.simulate()[0].op, GAMEPLAY_DAMAGE_OP);
    assert_eq!(output.simulate()[0].tick, 61);
    assert_eq!(output.reaction().len(), 1);
    assert_eq!(output.reaction()[0].rule_id, DEATH_RULE_ID);
    assert_eq!(output.reaction()[0].op, GAMEPLAY_DEATH_OP);
    assert_eq!(output.reaction()[0].tick, 61);
}
