//! RFC §6.2 / §13 PR4 动态组件绑定测试。

use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::resource::IsResource;
use bevy::ecs::system::{RunSystemOnce, SystemParamBuilder};
use bevy::ecs::world::World;

use super::*;
use crate::definition::{
    compile, CompiledSimulation, DeclarationFile, FrozenDefinition, HostAuthorization,
    NativeComponentSpec, NativeFieldSpec, RuleCapabilities,
};
use crate::identity::{StableEntityId, StableIdAllocator};
use crate::modding::{preflight_api4, ManifestInput};
use crate::snapshot::{EntitySnapshot, GlobalSnapshot};

const IDENTITY_JSON: &str = r#"{
  "components": [
    {
      "id": "engine:identity",
      "bind": "engine:stable_entity_id",
      "expose": ["value"],
      "access": "read_only"
    }
  ]
}"#;

const COMPONENTS_JSON: &str = r#"{
  "components": [
    {
      "id": "lab:thermal",
      "type_id": 7001,
      "version": 1,
      "persist": true,
      "fields": {
        "current_mc": {
          "id": 1, "type": "i32", "default": 20000,
          "unit": "milli_celsius", "audience": "subscribers"
        },
        "target_mc": {
          "id": 2, "type": "i32", "default": 20500,
          "unit": "milli_celsius", "audience": "owner"
        }
      }
    },
    {
      "id": "lab:heater",
      "type_id": 7002,
      "version": 1,
      "persist": true,
      "fields": {
        "enabled": { "id": 1, "type": "bool", "default": true },
        "step_mc": {
          "id": 2, "type": "i32", "default": 250,
          "min": 1, "max": 1000, "unit": "milli_celsius"
        }
      }
    }
  ]
}"#;

const PROTOTYPES_JSON: &str = r#"{
  "prototypes": [
    {
      "id": "lab:incubator",
      "residence": "global",
      "components": {
        "engine:identity": {},
        "lab:thermal": {},
        "lab:heater": {}
      }
    },
    {
      "id": "lab:hot",
      "residence": "global",
      "components": {
        "engine:identity": {},
        "lab:thermal": { "current_mc": 21000 },
        "lab:heater": { "enabled": false }
      }
    }
  ]
}"#;

const IDENTITY: StableTypeId = StableTypeId::new(2);
const THERMAL: StableTypeId = StableTypeId::new(7001);
const HEATER: StableTypeId = StableTypeId::new(7002);

fn fixture() -> FrozenDefinition {
    compile(
        &[
            DeclarationFile::new("engine", "data/identity.jsonc", IDENTITY_JSON),
            DeclarationFile::new("lab", "data/components.jsonc", COMPONENTS_JSON),
            DeclarationFile::new("lab", "data/prototypes.jsonc", PROTOTYPES_JSON),
        ],
        &HostAuthorization::with_stable_entity_id(),
    )
    .expect("动态组件夹具必须编译成功")
}

fn f(raw: u32) -> FieldId {
    FieldId::new(raw)
}

#[test]
fn reverse_registration_worlds_are_isolated() {
    let definition = fixture();
    let mut world_a = World::new();
    let mut world_b = World::new();
    let binding_a = DynamicWorld::bind(&mut world_a, &definition).unwrap();
    let binding_b = DynamicWorld::bind_with_order(&mut world_b, &definition, true).unwrap();

    let (entity_a, id_a) = binding_a
        .spawn_from_prototype(&mut world_a, "lab:incubator")
        .unwrap();
    let (entity_b, id_b) = binding_b
        .spawn_from_prototype(&mut world_b, "lab:incubator")
        .unwrap();
    assert_eq!(id_a, StableEntityId(1));
    assert_eq!(id_b, StableEntityId(1));

    assert_eq!(
        binding_a.read_field(&world_a, entity_a, THERMAL, f(1)),
        Ok(DynamicValue::I32(20000))
    );
    assert_eq!(
        binding_b.read_field(&world_b, entity_b, THERMAL, f(1)),
        Ok(DynamicValue::I32(20000))
    );
    assert_eq!(
        binding_a.read_field(&world_a, entity_a, HEATER, f(1)),
        Ok(DynamicValue::Bool(true))
    );
    assert_eq!(
        binding_b.read_field(&world_b, entity_b, HEATER, f(2)),
        Ok(DynamicValue::I32(250))
    );

    binding_a
        .write_field(
            &mut world_a,
            entity_a,
            THERMAL,
            f(1),
            FieldValue::I32(12345),
        )
        .unwrap();
    binding_b
        .write_field(&mut world_b, entity_b, HEATER, f(2), FieldValue::I32(777))
        .unwrap();

    assert_eq!(
        binding_a.read_field(&world_a, entity_a, THERMAL, f(1)),
        Ok(DynamicValue::I32(12345))
    );
    assert_eq!(
        binding_b.read_field(&world_b, entity_b, THERMAL, f(1)),
        Ok(DynamicValue::I32(20000))
    );
    assert_eq!(
        binding_a.read_field(&world_a, entity_a, HEATER, f(2)),
        Ok(DynamicValue::I32(250))
    );
    assert_eq!(
        binding_b.read_field(&world_b, entity_b, HEATER, f(2)),
        Ok(DynamicValue::I32(777))
    );
    assert_eq!(
        binding_a.read_field(&world_a, entity_a, IDENTITY, f(1)),
        Ok(DynamicValue::StableEntityId(StableEntityId(1)))
    );
    assert_eq!(
        binding_b.read_field(&world_b, entity_b, IDENTITY, f(1)),
        Ok(DynamicValue::StableEntityId(StableEntityId(1)))
    );

    let view = binding_a.read_only(&world_a).unwrap();
    assert_eq!(view.stable_entity_id(entity_a), Ok(StableEntityId(1)));
    assert_eq!(
        view.read_field(entity_a, THERMAL, f(1)),
        Ok(DynamicValue::I32(12345))
    );
}

#[test]
fn cross_world_use_is_rejected_everywhere() {
    let definition = fixture();
    let mut world_a = World::new();
    let mut world_b = World::new();
    let binding_a = DynamicWorld::bind(&mut world_a, &definition).unwrap();
    let binding_b = DynamicWorld::bind(&mut world_b, &definition).unwrap();
    let (entity_a, _) = binding_a
        .spawn_from_prototype(&mut world_a, "lab:incubator")
        .unwrap();
    let (entity_b, _) = binding_b
        .spawn_from_prototype(&mut world_b, "lab:incubator")
        .unwrap();

    assert_eq!(
        binding_a.read_field(&world_b, entity_b, THERMAL, f(1)),
        Err(DynamicError::CrossWorld)
    );
    assert_eq!(
        binding_a.write_field(&mut world_b, entity_b, THERMAL, f(1), FieldValue::I32(1),),
        Err(DynamicError::CrossWorld)
    );
    assert_eq!(
        binding_a.has_component(&world_b, entity_b, THERMAL),
        Err(DynamicError::CrossWorld)
    );
    assert_eq!(
        binding_a.add_component(&mut world_b, entity_b, THERMAL),
        Err(DynamicError::CrossWorld)
    );
    assert_eq!(
        binding_a.remove_component(&mut world_b, entity_b, THERMAL),
        Err(DynamicError::CrossWorld)
    );
    assert_eq!(
        binding_a.spawn_from_prototype(&mut world_b, "lab:incubator"),
        Err(DynamicError::CrossWorld)
    );
    assert!(matches!(
        binding_a.read_only(&world_b),
        Err(DynamicError::CrossWorld)
    ));
    assert_eq!(
        binding_b.read_field(&world_a, entity_a, THERMAL, f(1)),
        Err(DynamicError::CrossWorld)
    );
}

#[test]
fn moving_active_binding_to_another_world_is_rejected() {
    let definition = fixture();
    let mut world_a = World::new();
    let mut world_b = World::new();
    let binding_a = DynamicWorld::bind(&mut world_a, &definition).unwrap();
    let moved = world_a
        .remove_resource::<ActiveBinding>()
        .expect("ActiveBinding 应存在");
    assert_eq!(
        binding_a.spawn_from_prototype(&mut world_a, "lab:incubator"),
        Err(DynamicError::StaleBinding)
    );
    world_b.insert_resource(moved);
    assert_eq!(
        DynamicWorld::bind(&mut world_b, &definition).map(|_| ()),
        Err(DynamicError::CrossWorld)
    );
    assert_eq!(
        DynamicWorld::bind(&mut world_b, &definition).map(|_| ()),
        Err(DynamicError::CrossWorld),
        "旧 schema 的 WorldId 不会改写成新 World 的 ID"
    );
    world_b
        .remove_resource::<ActiveBinding>()
        .expect("跨 World 资源可移走");
    assert!(DynamicWorld::bind(&mut world_b, &definition).is_ok());
}

#[test]
fn add_remove_defaults_and_prototype_values_are_safe() {
    let definition = fixture();
    let mut world = World::new();
    let binding = DynamicWorld::bind(&mut world, &definition).unwrap();

    let entity = world.spawn_empty().id();
    world.entity_mut(entity).insert(StableEntityId(10));
    assert!(!binding.has_component(&world, entity, THERMAL).unwrap());
    assert!(binding.add_component(&mut world, entity, THERMAL).unwrap());
    assert!(binding.has_component(&world, entity, THERMAL).unwrap());
    assert_eq!(
        binding.read_field(&world, entity, THERMAL, f(1)),
        Ok(DynamicValue::I32(20000))
    );
    assert_eq!(
        binding.read_field(&world, entity, THERMAL, f(2)),
        Ok(DynamicValue::I32(20500))
    );

    binding
        .write_field(&mut world, entity, THERMAL, f(1), FieldValue::I32(4242))
        .unwrap();
    assert!(!binding.add_component(&mut world, entity, THERMAL).unwrap());
    assert_eq!(
        binding.read_field(&world, entity, THERMAL, f(1)),
        Ok(DynamicValue::I32(4242))
    );

    assert!(binding.add_component(&mut world, entity, HEATER).unwrap());
    assert_eq!(
        binding.read_field(&world, entity, HEATER, f(1)),
        Ok(DynamicValue::Bool(true))
    );
    assert_eq!(
        binding.read_field(&world, entity, HEATER, f(2)),
        Ok(DynamicValue::I32(250))
    );
    assert!(binding
        .remove_component(&mut world, entity, THERMAL)
        .unwrap());
    assert!(!binding.has_component(&world, entity, THERMAL).unwrap());
    assert_eq!(
        binding.read_field(&world, entity, THERMAL, f(1)),
        Err(DynamicError::MissingComponent { type_id: THERMAL })
    );
    assert!(!binding
        .remove_component(&mut world, entity, THERMAL)
        .unwrap());
    assert!(binding.has_component(&world, entity, HEATER).unwrap());
    assert_eq!(
        binding.read_field(&world, entity, HEATER, f(2)),
        Ok(DynamicValue::I32(250))
    );
    assert!(binding.add_component(&mut world, entity, THERMAL).unwrap());
    assert_eq!(
        binding.read_field(&world, entity, THERMAL, f(1)),
        Ok(DynamicValue::I32(20000))
    );

    let (hot, hot_id) = binding.spawn_from_prototype(&mut world, "lab:hot").unwrap();
    assert_eq!(hot_id, StableEntityId(11));
    assert_eq!(
        binding.read_field(&world, hot, THERMAL, f(1)),
        Ok(DynamicValue::I32(21000))
    );
    assert_eq!(
        binding.read_field(&world, hot, THERMAL, f(2)),
        Ok(DynamicValue::I32(20500))
    );
    assert_eq!(
        binding.read_field(&world, hot, HEATER, f(1)),
        Ok(DynamicValue::Bool(false))
    );
    assert_eq!(
        binding.read_field(&world, hot, HEATER, f(2)),
        Ok(DynamicValue::I32(250))
    );
}

#[test]
fn range_type_and_readonly_checks_reject_bad_writes() {
    let definition = fixture();
    let mut world = World::new();
    let binding = DynamicWorld::bind(&mut world, &definition).unwrap();
    let (entity, _) = binding
        .spawn_from_prototype(&mut world, "lab:incubator")
        .unwrap();

    assert_eq!(
        binding.write_field(&mut world, entity, HEATER, f(2), FieldValue::I32(0)),
        Err(DynamicError::OutOfRange {
            type_id: HEATER,
            field: f(2),
            value: 0,
            min: Some(1),
            max: Some(1000),
        })
    );
    assert_eq!(
        binding.write_field(&mut world, entity, HEATER, f(2), FieldValue::I32(1001)),
        Err(DynamicError::OutOfRange {
            type_id: HEATER,
            field: f(2),
            value: 1001,
            min: Some(1),
            max: Some(1000),
        })
    );
    assert_eq!(
        binding.write_field(&mut world, entity, THERMAL, f(1), FieldValue::Bool(true)),
        Err(DynamicError::WrongType {
            type_id: THERMAL,
            field: f(1),
        })
    );
    assert_eq!(
        binding.write_field(&mut world, entity, IDENTITY, f(1), FieldValue::I32(1)),
        Err(DynamicError::ReadOnly {
            type_id: IDENTITY,
            field: Some(f(1)),
        })
    );
    assert_eq!(
        binding.add_component(&mut world, entity, IDENTITY),
        Err(DynamicError::ReadOnly {
            type_id: IDENTITY,
            field: None,
        })
    );
    assert_eq!(
        binding.remove_component(&mut world, entity, IDENTITY),
        Err(DynamicError::ReadOnly {
            type_id: IDENTITY,
            field: None,
        })
    );
    assert_eq!(
        binding.write_field(&mut world, entity, THERMAL, f(99), FieldValue::I32(1)),
        Err(DynamicError::UnknownField {
            type_id: THERMAL,
            field: f(99),
        })
    );
    assert_eq!(
        binding.write_field(
            &mut world,
            entity,
            StableTypeId::new(9999),
            f(1),
            FieldValue::I32(1)
        ),
        Err(DynamicError::UnknownComponent(StableTypeId::new(9999)))
    );
    assert_eq!(
        binding.read_field(&world, entity, HEATER, f(2)),
        Ok(DynamicValue::I32(250))
    );
}

#[test]
fn authoritative_creation_is_monotonic_and_never_reuses_deleted_ids() {
    let definition = fixture();
    let mut world = World::new();
    let binding = DynamicWorld::bind(&mut world, &definition).unwrap();

    let (first, first_id) = binding
        .spawn_from_prototype(&mut world, "lab:incubator")
        .unwrap();
    assert_eq!(first_id, StableEntityId(1));
    assert_eq!(world.resource::<StableIdAllocator>().next_id(), 2);
    world.despawn(first);

    let (second, second_id) = binding
        .spawn_from_prototype(&mut world, "lab:incubator")
        .unwrap();
    assert_eq!(
        second_id,
        StableEntityId(2),
        "删除后不能重新分配同一个稳定 ID"
    );
    assert_ne!(first_id, second_id);

    let existing = world.spawn(StableEntityId(50)).id();
    let (_third, third_id) = binding
        .spawn_from_prototype(&mut world, "lab:incubator")
        .unwrap();
    assert_eq!(
        third_id,
        StableEntityId(51),
        "发号器必须与现有实体的最大稳定 ID 同步"
    );
    assert_eq!(world.resource::<StableIdAllocator>().next_id(), 52);

    world.despawn(second);
    world.despawn(existing);
    let (_fourth, fourth_id) = binding
        .spawn_from_prototype(&mut world, "lab:incubator")
        .unwrap();
    assert_eq!(fourth_id, StableEntityId(52));
    assert_eq!(world.resource::<StableIdAllocator>().next_id(), 53);
}

#[test]
fn u64_max_stable_id_is_rejected_without_panic() {
    let definition = fixture();
    let mut world = World::new();
    world.insert_resource(StableIdAllocator::default());
    world.resource_mut::<StableIdAllocator>().restore(u64::MAX);
    let binding = DynamicWorld::bind(&mut world, &definition).unwrap();
    let before = world.iter_entities().count();
    assert_eq!(
        binding.spawn_from_prototype(&mut world, "lab:incubator"),
        Err(DynamicError::StableEntityIdExhausted)
    );
    assert_eq!(world.iter_entities().count(), before);

    world
        .resource_mut::<StableIdAllocator>()
        .restore(u64::MAX - 1);
    let (_entity, id) = binding
        .spawn_from_prototype(&mut world, "lab:incubator")
        .unwrap();
    assert_eq!(id, StableEntityId(u64::MAX - 1));
    assert_eq!(world.resource::<StableIdAllocator>().next_id(), u64::MAX);
    assert_eq!(
        binding.spawn_from_prototype(&mut world, "lab:incubator"),
        Err(DynamicError::StableEntityIdExhausted)
    );

    let mut world_with_max = World::new();
    world_with_max.spawn(StableEntityId(u64::MAX));
    let max_binding = DynamicWorld::bind(&mut world_with_max, &definition).unwrap();
    assert_eq!(
        max_binding.spawn_from_prototype(&mut world_with_max, "lab:incubator"),
        Err(DynamicError::StableEntityIdExhausted)
    );
}

#[test]
fn idempotent_bind_and_definition_switch_are_checked() {
    let definition = fixture();
    let mut world = World::new();
    let binding = DynamicWorld::bind(&mut world, &definition).unwrap();
    let (entity, _) = binding
        .spawn_from_prototype(&mut world, "lab:incubator")
        .unwrap();

    let again = DynamicWorld::bind(&mut world, &definition).unwrap();
    assert_eq!(
        again.read_field(&world, entity, THERMAL, f(1)),
        Ok(DynamicValue::I32(20000))
    );
    assert!(!again.add_component(&mut world, entity, THERMAL).unwrap());

    let changed = compile(
        &[
            DeclarationFile::new("engine", "data/identity.jsonc", IDENTITY_JSON),
            DeclarationFile::new(
                "lab",
                "data/components.jsonc",
                COMPONENTS_JSON.replace("\"default\": 20000", "\"default\": 20001"),
            ),
            DeclarationFile::new("lab", "data/prototypes.jsonc", PROTOTYPES_JSON),
        ],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap();
    assert!(matches!(
        DynamicWorld::bind(&mut world, &changed),
        Err(DynamicError::DefinitionMismatch)
    ));
}

#[test]
fn direct_columns_match_filtered_rows_with_compact_layout_and_sparse_exclusion() {
    #[derive(Component)]
    #[component(storage = "SparseSet")]
    struct Excluded;

    for sparse in [false, true] {
        let mut world = World::new();
        DynamicWorld::enable_compact_layout(&mut world).unwrap();
        if sparse {
            DynamicWorld::register_query_exclusion_marker::<Excluded>(&mut world);
        }
        let binding = DynamicWorld::bind(&mut world, &fixture()).unwrap();
        for value in 1..=4 {
            let (entity, _) = binding
                .spawn_from_prototype(&mut world, "lab:incubator")
                .unwrap();
            binding
                .write_field(&mut world, entity, HEATER, f(2), FieldValue::I32(value))
                .unwrap();
            if value == 2 {
                world.entity_mut(entity).insert(Excluded);
            }
        }
        let query = binding
            .read_query([THERMAL, HEATER], [(HEATER, f(2)), (HEATER, f(1))])
            .unwrap()
            .with_world_exclusion_markers(&world)
            .unwrap();
        let system = (query.direct_param_builder(),)
            .build_state(&mut world)
            .build_system(|param: DirectReadParam<'_, '_>| {
                let mut rows = Vec::new();
                let ordered = param
                    .visit_ordered(4, |id, _, values| {
                        rows.push((id.0, values.to_vec()));
                    })
                    .unwrap();
                assert!(ordered);
                rows
            });
        let rows = world.run_system_once(system).unwrap();
        let expected: Vec<_> = (1..=4)
            .filter(|&id| !sparse || id != 2)
            .map(|id| {
                (
                    id,
                    vec![DynamicValue::Bool(true), DynamicValue::I32(id as i32)],
                )
            })
            .collect();
        assert_eq!(rows, expected);
    }
}

#[test]
fn dense_factory_readers_preserve_slots_for_each_small_width() {
    let mut world = World::new();
    DynamicWorld::enable_compact_layout(&mut world).unwrap();
    let binding = DynamicWorld::bind(&mut world, &fixture()).unwrap();
    for prototype in ["lab:incubator", "lab:hot"] {
        binding.spawn_from_prototype(&mut world, prototype).unwrap();
    }
    let fields = [
        (HEATER, f(1)),
        (THERMAL, f(2)),
        (HEATER, f(2)),
        (THERMAL, f(1)),
    ];
    for width in 0..=fields.len() {
        let query = binding
            .read_query([HEATER, THERMAL], fields[..width].iter().copied())
            .unwrap();
        let system = (query.direct_param_builder(),)
            .build_state(&mut world)
            .build_system(|param: DirectReadParam<'_, '_>| {
                let expected = param.read_batch_bounded(2).unwrap();
                let mut count = 0;
                let ordered = param
                    .visit_ordered(2, |id, entity, values| {
                        let (expected_id, expected_entity, offset) = expected.subjects[count];
                        assert_eq!((id, entity), (expected_id, expected_entity));
                        assert_eq!(
                            values,
                            &expected.values[offset..offset + expected.keys.len()]
                        );
                        count += 1;
                    })
                    .unwrap();
                assert!(ordered);
                assert_eq!(count, 2);
            });
        world.run_system_once(system).unwrap();
    }
}

#[test]
fn column_commit_checks_identity_and_all_ranges_before_marking_changes() {
    let mut world = World::new();
    let binding = DynamicWorld::bind(&mut world, &fixture()).unwrap();
    let (a, first) = binding
        .spawn_from_prototype(&mut world, "lab:incubator")
        .unwrap();
    let (b, second) = binding
        .spawn_from_prototype(&mut world, "lab:incubator")
        .unwrap();
    let ticks = |world: &World, entity: Entity| {
        let subject = world.entity(entity);
        subject
            .archetype()
            .components()
            .iter()
            .map(|&id| subject.get_change_ticks_by_id(id).unwrap().changed)
            .collect::<Vec<_>>()
    };
    let before = ticks(&world, a);
    let other = ticks(&world, b);
    world.increment_change_tick();
    let commit = |world: &mut World, ids: &[StableEntityId], rows: &[u32], values: &[i32]| {
        binding.try_column_commit(world, &[a, b], ids, (HEATER, f(2)), rows, values)
    };
    assert!(!commit(&mut world, &[second, first], &[0], &[500]));
    assert!(!commit(&mut world, &[first, second], &[0, 1], &[500, 1001]));
    assert!(!commit(&mut world, &[first, second], &[0, 2], &[500, 500]));
    assert_eq!(ticks(&world, a), before);
    assert_eq!(
        binding.read_field(&world, a, HEATER, f(2)),
        Ok(DynamicValue::I32(250))
    );
    assert!(commit(&mut world, &[first, second], &[0], &[500]));
    assert_ne!(ticks(&world, a), before);
    assert_eq!(ticks(&world, b), other);
    assert_eq!(
        binding.read_field(&world, a, HEATER, f(2)),
        Ok(DynamicValue::I32(500))
    );
}

#[test]
fn batch_commit_preflights_every_field_before_marking_changes() {
    let mut world = World::new();
    let binding = DynamicWorld::bind(&mut world, &fixture()).unwrap();
    let (entity, _) = binding
        .spawn_from_prototype(&mut world, "lab:incubator")
        .unwrap();
    let ticks = |world: &World| {
        let subject = world.entity(entity);
        subject
            .archetype()
            .components()
            .iter()
            .map(|&id| subject.get_change_ticks_by_id(id).unwrap().changed)
            .collect::<Vec<_>>()
    };
    let before = ticks(&world);
    world.increment_change_tick();
    let valid = (entity, HEATER, f(2), FieldValue::I32(500));
    let invalid = (entity, HEATER, f(2), FieldValue::I32(1001));
    assert!(matches!(
        binding.commit_fields(&mut world, [valid, invalid].into_iter()),
        Err((1, DynamicError::OutOfRange { .. }))
    ));
    assert_eq!(ticks(&world), before);
    assert_eq!(
        binding.read_field(&world, entity, HEATER, f(2)),
        Ok(DynamicValue::I32(250))
    );
    binding
        .commit_fields(&mut world, [valid].into_iter())
        .unwrap();
    assert_ne!(ticks(&world), before);
    assert_eq!(
        binding.read_field(&world, entity, HEATER, f(2)),
        Ok(DynamicValue::I32(500))
    );
}

#[test]
fn validate_write_is_side_effect_free_and_shared_with_write_field() {
    let definition = fixture();
    let mut world = World::new();
    let binding = DynamicWorld::bind(&mut world, &definition).unwrap();
    let (entity, _) = binding
        .spawn_from_prototype(&mut world, "lab:incubator")
        .unwrap();

    assert_eq!(
        binding.validate_write(&world, entity, HEATER, f(2), FieldValue::I32(500)),
        Ok(())
    );
    assert_eq!(
        binding.read_field(&world, entity, HEATER, f(2)),
        Ok(DynamicValue::I32(250)),
        "validate_write 不得写入或改变组件"
    );
    assert_eq!(
        binding.validate_write(&world, entity, HEATER, f(2), FieldValue::I32(1001)),
        Err(DynamicError::OutOfRange {
            type_id: HEATER,
            field: f(2),
            value: 1001,
            min: Some(1),
            max: Some(1000),
        })
    );
    assert_eq!(
        binding.validate_write(&world, entity, THERMAL, f(1), FieldValue::Bool(true)),
        Err(DynamicError::WrongType {
            type_id: THERMAL,
            field: f(1),
        })
    );
    assert_eq!(
        binding.validate_write(&world, entity, IDENTITY, f(1), FieldValue::I32(1)),
        Err(DynamicError::ReadOnly {
            type_id: IDENTITY,
            field: Some(f(1)),
        })
    );
    assert_eq!(
        binding.validate_write(&world, entity, THERMAL, f(99), FieldValue::I32(1)),
        Err(DynamicError::UnknownField {
            type_id: THERMAL,
            field: f(99),
        })
    );

    let clone = binding.clone();
    assert_eq!(
        clone.validate_write(&world, entity, HEATER, f(2), FieldValue::I32(500)),
        Ok(())
    );
    binding
        .write_field(&mut world, entity, HEATER, f(2), FieldValue::I32(500))
        .unwrap();
    assert_eq!(
        clone.read_field(&world, entity, HEATER, f(2)),
        Ok(DynamicValue::I32(500))
    );

    let missing = world.spawn_empty().id();
    world.despawn(missing);
    assert_eq!(
        binding.validate_write(&world, missing, HEATER, f(2), FieldValue::I32(1)),
        Err(DynamicError::MissingEntity)
    );
    let bare = world.spawn_empty().id();
    assert_eq!(
        binding.validate_write(&world, bare, HEATER, f(2), FieldValue::I32(1)),
        Err(DynamicError::MissingComponent { type_id: HEATER })
    );
}

#[derive(Component)]
struct NativeProbe {
    count: i32,
    fail: bool,
}

#[derive(Component)]
struct OtherProbe {
    count: i32,
}

fn read_probe(probe: &NativeProbe, field: FieldId) -> Option<FieldValue> {
    if probe.fail {
        return None;
    }
    (field.get() == 1).then_some(FieldValue::I32(probe.count))
}

fn read_other_probe(probe: &OtherProbe, field: FieldId) -> Option<FieldValue> {
    (field.get() == 1).then_some(FieldValue::I32(probe.count))
}

fn probe_spec() -> NativeComponentSpec {
    NativeComponentSpec::new("lab:probe", "lab:probe", StableTypeId::new(500), 1)
        .with_fields([NativeFieldSpec::i32("count", f(1))])
}

const NATIVE_MANIFEST: &str = r#"{
  "id": "lab",
  "version": 1,
  "engine_api": 4,
  "declarations": ["data/components.jsonc", "data/prototypes.jsonc"],
  "rules": [],
  "views": []
}"#;
const NATIVE_COMPONENTS: &str = r#"{
  "components": [
    {
      "id": "lab:probe",
      "bind": "lab:probe",
      "expose": ["count"],
      "access": "read_only"
    },
    {
      "id": "lab:dynamic",
      "type_id": 7001,
      "version": 1,
      "persist": true,
      "fields": {
        "value": { "id": 1, "type": "i32", "default": 7 }
      }
    }
  ]
}"#;
const NATIVE_PROTOTYPES: &str = r#"{
  "prototypes": [
    {
      "id": "lab:uses_probe",
      "residence": "global",
      "components": { "lab:probe": {} }
    }
  ]
}"#;
const NATIVE_PROBE: StableTypeId = StableTypeId::new(500);
const NATIVE_DYNAMIC: StableTypeId = StableTypeId::new(7001);

fn native_declarations() -> Vec<DeclarationFile> {
    vec![
        DeclarationFile::new("lab", "data/components.jsonc", NATIVE_COMPONENTS),
        DeclarationFile::new("lab", "data/prototypes.jsonc", NATIVE_PROTOTYPES),
    ]
}

fn compile_native<T: Component>(
    spec: NativeComponentSpec,
    read: fn(&T, FieldId) -> Option<FieldValue>,
) -> CompiledSimulation {
    let host = HostAuthorization::new()
        .with_native_component::<T>(spec, read)
        .expect("宿主原生注册成功");
    let preflight = preflight_api4(&[ManifestInput::new("lab/mod.json", NATIVE_MANIFEST)])
        .expect("原生夹具清单预检成功");
    preflight
        .compile_simulation(
            &native_declarations(),
            &[],
            &[],
            &host,
            &RuleCapabilities::with_core_ops(),
        )
        .expect("原生夹具编译成功")
}

#[test]
fn bind_compiled_binds_typed_native_reads_queries_and_rejects_unsafe_ops() {
    let compiled = compile_native::<NativeProbe>(probe_spec(), read_probe);
    let mut world = World::new();
    let binding = DynamicWorld::bind_compiled(&mut world, &compiled).unwrap();
    let entity = world
        .spawn((
            StableEntityId(1),
            NativeProbe {
                count: 42,
                fail: false,
            },
        ))
        .id();
    assert!(binding
        .add_component(&mut world, entity, NATIVE_DYNAMIC)
        .unwrap());
    assert!(binding.has_component(&world, entity, NATIVE_PROBE).unwrap());
    assert_eq!(
        binding.read_field(&world, entity, NATIVE_PROBE, f(1)),
        Ok(DynamicValue::I32(42))
    );
    assert_eq!(
        binding.read_field(&world, entity, NATIVE_DYNAMIC, f(1)),
        Ok(DynamicValue::I32(7))
    );
    assert_eq!(
        binding.write_field(&mut world, entity, NATIVE_PROBE, f(1), FieldValue::I32(1)),
        Err(DynamicError::ReadOnly {
            type_id: NATIVE_PROBE,
            field: Some(f(1)),
        })
    );
    assert_eq!(
        binding.remove_component(&mut world, entity, NATIVE_PROBE),
        Err(DynamicError::ReadOnly {
            type_id: NATIVE_PROBE,
            field: None,
        })
    );
    assert_eq!(
        binding.add_component(&mut world, entity, NATIVE_PROBE),
        Err(DynamicError::ReadOnly {
            type_id: NATIVE_PROBE,
            field: None,
        })
    );

    let query = binding
        .read_query([NATIVE_PROBE], [(NATIVE_PROBE, f(1))])
        .unwrap();
    assert_eq!(
        query.required_components().collect::<Vec<_>>(),
        vec![IDENTITY, NATIVE_PROBE]
    );
    assert_eq!(
        query.read_components().collect::<Vec<_>>(),
        vec![IDENTITY, NATIVE_PROBE]
    );
    let system = (query.param_builder(),)
        .build_state(&mut world)
        .build_system(|param: RuleReadParam<'_, '_>| param.readings());
    let rows = world.run_system_once(system).unwrap().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].stable_id, StableEntityId(1));
    assert_eq!(
        rows[0].fields.get(&(NATIVE_PROBE, f(1))),
        Some(&DynamicValue::I32(42))
    );

    world.entity_mut(entity).insert(NativeProbe {
        count: 0,
        fail: true,
    });
    assert_eq!(
        binding.read_field(&world, entity, NATIVE_PROBE, f(1)),
        Err(DynamicError::NativeReadFailed {
            type_id: NATIVE_PROBE,
            field: f(1),
        })
    );
    let system = (query.param_builder(),)
        .build_state(&mut world)
        .build_system(|param: RuleReadParam<'_, '_>| param.readings());
    assert_eq!(
        world.run_system_once(system).unwrap(),
        Err(DynamicError::NativeReadFailed {
            type_id: NATIVE_PROBE,
            field: f(1),
        })
    );

    world.entity_mut(entity).insert(NativeProbe {
        count: 42,
        fail: false,
    });
    assert_eq!(
        binding.spawn_from_prototype(&mut world, "lab:uses_probe"),
        Err(DynamicError::NativeConstructUnavailable {
            type_id: NATIVE_PROBE,
        })
    );
    assert_eq!(
        binding.capture_entities(&world),
        Err(PersistError::NativePersistenceUnsupported {
            type_id: NATIVE_PROBE,
        })
    );

    assert!(DynamicWorld::bind_compiled(&mut world, &compiled).is_ok());
    let other = compile_native::<OtherProbe>(probe_spec(), read_other_probe);
    assert_eq!(
        DynamicWorld::bind_compiled(&mut world, &other).map(|_| ()),
        Err(DynamicError::NativeBindingMismatch {
            type_id: NATIVE_PROBE,
        })
    );
}

#[derive(Component, Debug, PartialEq, Eq)]
struct PersistentProbe {
    count: i32,
    tag: i32,
}

fn read_persistent_probe(probe: &PersistentProbe, field: FieldId) -> Option<FieldValue> {
    match field.get() {
        1 => Some(FieldValue::I32(probe.count)),
        2 => Some(FieldValue::I32(probe.tag)),
        _ => None,
    }
}

fn restore_persistent_probe(
    fields: &BTreeMap<FieldId, FieldValue>,
) -> Result<PersistentProbe, String> {
    let read = |raw: u32| -> Result<i32, String> {
        match fields.get(&f(raw)) {
            Some(FieldValue::I32(value)) => Ok(*value),
            _ => Err(format!("持久探针缺少字段 {raw}")),
        }
    };
    let count = read(1)?;
    let tag = read(2)?;
    if count < 0 {
        return Err("count 不能为负".to_string());
    }
    Ok(PersistentProbe { count, tag })
}

fn persistent_probe_spec() -> NativeComponentSpec {
    NativeComponentSpec::new("lab:probe", "lab:probe", StableTypeId::new(501), 1).with_fields([
        NativeFieldSpec::i32("count", f(1)),
        NativeFieldSpec::i32("tag", f(2)),
    ])
}

const PERSISTENT_PROBE: StableTypeId = StableTypeId::new(501);

const MIXED_COMPONENTS: &str = r#"{
  "components": [
    {
      "id": "lab:probe",
      "bind": "lab:probe",
      "expose": ["count", "tag"],
      "access": "read_only"
    },
    {
      "id": "lab:dynamic",
      "type_id": 7001,
      "version": 1,
      "persist": true,
      "fields": {
        "value": { "id": 1, "type": "i32", "default": 7 }
      }
    }
  ]
}"#;

const MIXED_PROTOTYPES: &str = r#"{
  "prototypes": [
    {
      "id": "lab:mixed",
      "residence": "global",
      "components": { "lab:dynamic": {} }
    }
  ]
}"#;

fn compile_persistent_probe(partial_expose: bool) -> CompiledSimulation {
    let mut host = HostAuthorization::new();
    host.register_persistent_native_component::<PersistentProbe>(
        persistent_probe_spec(),
        read_persistent_probe,
        restore_persistent_probe,
    )
    .expect("持久原生探针注册成功");
    let components = if partial_expose {
        MIXED_COMPONENTS.replace(
            "\"expose\": [\"count\", \"tag\"]",
            "\"expose\": [\"count\"]",
        )
    } else {
        MIXED_COMPONENTS.to_string()
    };
    let preflight = preflight_api4(&[ManifestInput::new("lab/mod.json", NATIVE_MANIFEST)])
        .expect("混合夹具清单预检成功");
    preflight
        .compile_simulation(
            &[
                DeclarationFile::new("lab", "data/components.jsonc", components),
                DeclarationFile::new("lab", "data/prototypes.jsonc", MIXED_PROTOTYPES),
            ],
            &[],
            &[],
            &host,
            &RuleCapabilities::with_core_ops(),
        )
        .expect("混合夹具编译成功")
}

fn snapshot_of(entities: Vec<EntitySnapshot>) -> GlobalSnapshot {
    let next_entity_id = entities
        .iter()
        .map(|entity| entity.id.0 + 1)
        .max()
        .unwrap_or(1);
    GlobalSnapshot {
        tick: 0,
        fixed_hz: 60,
        next_entity_id,
        definition: b"mixed-dynamic-native".to_vec(),
        modules: Vec::new(),
        entities,
        rule_timers: Vec::new(),
        entered: Vec::new(),
    }
}

fn entity_with_stable_id(world: &World, id: StableEntityId) -> Entity {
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
fn persistent_native_and_dynamic_components_round_trip_across_worlds() {
    let compiled = compile_persistent_probe(false);
    let mut source = World::new();
    let source_binding = DynamicWorld::bind_compiled(&mut source, &compiled).unwrap();
    let (first, first_id) = source_binding
        .spawn_from_prototype(&mut source, "lab:mixed")
        .unwrap();
    let (second, second_id) = source_binding
        .spawn_from_prototype(&mut source, "lab:mixed")
        .unwrap();
    source
        .entity_mut(first)
        .insert(PersistentProbe { count: 42, tag: 9 });
    source
        .entity_mut(second)
        .insert(PersistentProbe { count: 5, tag: 3 });
    source_binding
        .write_field(
            &mut source,
            first,
            NATIVE_DYNAMIC,
            f(1),
            FieldValue::I32(123),
        )
        .unwrap();
    source_binding
        .write_field(
            &mut source,
            second,
            NATIVE_DYNAMIC,
            f(1),
            FieldValue::I32(456),
        )
        .unwrap();

    let captured = source_binding.capture_entities(&source).unwrap();
    assert_eq!(captured.len(), 2);
    assert!(captured.iter().all(|entity| entity.components.len() == 2));
    let snapshot = snapshot_of(captured.clone());
    assert_eq!(snapshot.next_entity_id, 3);

    let mut target = World::new();
    let target_binding = DynamicWorld::bind_compiled(&mut target, &compiled).unwrap();
    target_binding
        .restore_entities(&mut target, &snapshot)
        .unwrap();

    assert_eq!(target_binding.capture_entities(&target).unwrap(), captured);
    let restored_first = entity_with_stable_id(&target, first_id);
    let restored_second = entity_with_stable_id(&target, second_id);
    assert_eq!(
        target.get::<PersistentProbe>(restored_first),
        Some(&PersistentProbe { count: 42, tag: 9 })
    );
    assert_eq!(
        target.get::<PersistentProbe>(restored_second),
        Some(&PersistentProbe { count: 5, tag: 3 })
    );
    assert_eq!(
        target_binding.read_field(&target, restored_first, NATIVE_DYNAMIC, f(1)),
        Ok(DynamicValue::I32(123))
    );
    assert_eq!(
        target_binding.read_field(&target, restored_second, NATIVE_DYNAMIC, f(1)),
        Ok(DynamicValue::I32(456))
    );
    assert_eq!(
        target.resource::<StableIdAllocator>().next_id(),
        snapshot.next_entity_id
    );
    assert_eq!(
        source.get::<PersistentProbe>(first),
        Some(&PersistentProbe { count: 42, tag: 9 })
    );
}

#[test]
fn restore_rejects_partially_exposed_persistent_native_component() {
    let full = compile_persistent_probe(false);
    let partial = compile_persistent_probe(true);
    let partial_definition = partial.definition().component("lab:probe").unwrap();
    assert!(!partial_definition.persist);
    assert_eq!(partial_definition.fields.len(), 1);
    let partial_spec = partial
        .native_registry()
        .spec_by_binding("lab:probe")
        .unwrap();
    assert!(!partial_spec.is_persistent());
    assert_eq!(partial_spec.fields.len(), 1);

    let mut source = World::new();
    let source_binding = DynamicWorld::bind_compiled(&mut source, &full).unwrap();
    let (entity, _) = source_binding
        .spawn_from_prototype(&mut source, "lab:mixed")
        .unwrap();
    source
        .entity_mut(entity)
        .insert(PersistentProbe { count: 8, tag: 4 });
    let captured = source_binding.capture_entities(&source).unwrap();
    let snapshot = snapshot_of(captured);

    let mut target = World::new();
    let target_binding = DynamicWorld::bind_compiled(&mut target, &partial).unwrap();
    assert_eq!(
        target_binding.restore_entities(&mut target, &snapshot),
        Err(PersistError::NativePersistenceUnsupported {
            type_id: PERSISTENT_PROBE,
        })
    );
    assert_eq!(ordinary_entity_count(&target), 0);
    assert!(target.get_resource::<StableIdAllocator>().is_none());
}

#[test]
fn later_entity_constructor_failure_leaves_world_and_allocator_unchanged() {
    let compiled = compile_persistent_probe(false);
    let mut source = World::new();
    let source_binding = DynamicWorld::bind_compiled(&mut source, &compiled).unwrap();
    let (first, _) = source_binding
        .spawn_from_prototype(&mut source, "lab:mixed")
        .unwrap();
    let (second, _) = source_binding
        .spawn_from_prototype(&mut source, "lab:mixed")
        .unwrap();
    source
        .entity_mut(first)
        .insert(PersistentProbe { count: 10, tag: 1 });
    source
        .entity_mut(second)
        .insert(PersistentProbe { count: -1, tag: 2 });
    source_binding
        .write_field(
            &mut source,
            first,
            NATIVE_DYNAMIC,
            f(1),
            FieldValue::I32(99),
        )
        .unwrap();
    let captured = source_binding.capture_entities(&source).unwrap();
    let snapshot = snapshot_of(captured);
    let before = snapshot.clone();

    let mut fresh = World::new();
    let fresh_binding = DynamicWorld::bind_compiled(&mut fresh, &compiled).unwrap();
    assert_eq!(
        fresh_binding.restore_entities(&mut fresh, &snapshot),
        Err(PersistError::NativeRestoreFailed {
            type_id: PERSISTENT_PROBE,
            message: "count 不能为负".to_string(),
        })
    );
    assert_eq!(snapshot, before);
    assert_eq!(ordinary_entity_count(&fresh), 0);
    assert!(fresh.get_resource::<StableIdAllocator>().is_none());

    let mut seeded = World::new();
    seeded.insert_resource(StableIdAllocator::default());
    seeded.resource_mut::<StableIdAllocator>().restore(77);
    let seeded_binding = DynamicWorld::bind_compiled(&mut seeded, &compiled).unwrap();
    assert_eq!(
        seeded_binding.restore_entities(&mut seeded, &snapshot),
        Err(PersistError::NativeRestoreFailed {
            type_id: PERSISTENT_PROBE,
            message: "count 不能为负".to_string(),
        })
    );
    assert_eq!(ordinary_entity_count(&seeded), 0);
    assert_eq!(seeded.resource::<StableIdAllocator>().next_id(), 77);
}

const ALIGNED_COMPONENTS_JSON: &str = r#"{
  "components": [
    {
      "id": "lab:thermal",
      "type_id": 7001,
      "version": 1,
      "persist": true,
      "fields": {
        "current_mc": { "id": 1, "type": "i32", "default": 20000 },
        "target_mc": { "id": 2, "type": "i32", "default": 20500 }
      }
    },
    {
      "id": "lab:heater",
      "type_id": 7002,
      "version": 1,
      "persist": true,
      "fields": {
        "enabled": { "id": 1, "type": "bool", "default": true },
        "step_mc": {
          "id": 2, "type": "i32", "default": 250,
          "min": 1, "max": 1000
        }
      }
    },
    {
      "id": "lab:interleaved",
      "type_id": 7003,
      "version": 1,
      "persist": true,
      "fields": {
        "flag_a": { "id": 1, "type": "bool", "default": true },
        "value": {
          "id": 2, "type": "i32", "default": 42,
          "min": -50, "max": 50
        },
        "flag_b": { "id": 3, "type": "bool", "default": false },
        "limit": { "id": 4, "type": "i32", "default": 7 }
      }
    }
  ]
}"#;

const ALIGNED_PROTOTYPES_JSON: &str = r#"{
  "prototypes": [
    {
      "id": "lab:aligned",
      "residence": "global",
      "components": {
        "engine:identity": {},
        "lab:thermal": {},
        "lab:heater": {},
        "lab:interleaved": {}
      }
    }
  ]
}"#;

const INTERLEAVED: StableTypeId = StableTypeId::new(7003);

fn aligned_fixture() -> FrozenDefinition {
    compile(
        &[
            DeclarationFile::new("engine", "data/identity.jsonc", IDENTITY_JSON),
            DeclarationFile::new("lab", "data/components.jsonc", ALIGNED_COMPONENTS_JSON),
            DeclarationFile::new("lab", "data/prototypes.jsonc", ALIGNED_PROTOTYPES_JSON),
        ],
        &HostAuthorization::with_stable_entity_id(),
    )
    .expect("对齐布局夹具必须编译成功")
}

fn dynamic_layout_of(plan: &ComponentPlan) -> &layout::DynamicLayout {
    match &plan.storage {
        StoragePlan::Dynamic(layout) => layout,
        _ => panic!("动态组件应规划为 DynamicLayout"),
    }
}

#[test]
fn aligned_compact_layout_reorders_interleaved_fields_within_aligned_one_size() {
    let definition = aligned_fixture();
    let component = definition.component("lab:interleaved").unwrap();
    let default_plan = layout::plan_component(component, DynamicLayoutMode::FieldIdOrder).unwrap();
    let compact_plan =
        layout::plan_component(component, DynamicLayoutMode::AlignedCompact).unwrap();
    let default_layout = dynamic_layout_of(&default_plan);
    let compact_layout = dynamic_layout_of(&compact_plan);

    assert_eq!(default_layout.size, 10);
    assert_eq!(compact_layout.size, 10, "重排不得改变紧凑字节总大小");
    assert!(std::alloc::Layout::from_size_align(default_layout.size, 1).is_ok());
    assert!(std::alloc::Layout::from_size_align(compact_layout.size, 1).is_ok());
    assert_ne!(
        default_plan.descriptor_name, compact_plan.descriptor_name,
        "不同物理布局必须使用不同描述符名"
    );

    assert_eq!(
        default_layout.fields[&f(1)].encoding,
        layout::FieldEncoding::Bool { offset: 0 }
    );
    assert_eq!(
        default_layout.fields[&f(2)].encoding,
        layout::FieldEncoding::I32 { offset: 1 }
    );
    assert_eq!(
        default_layout.fields[&f(3)].encoding,
        layout::FieldEncoding::Bool { offset: 5 }
    );
    assert_eq!(
        default_layout.fields[&f(4)].encoding,
        layout::FieldEncoding::I32 { offset: 6 }
    );

    assert_eq!(
        compact_layout.fields[&f(2)].encoding,
        layout::FieldEncoding::I32 { offset: 0 }
    );
    assert_eq!(
        compact_layout.fields[&f(4)].encoding,
        layout::FieldEncoding::I32 { offset: 4 }
    );
    assert_eq!(
        compact_layout.fields[&f(1)].encoding,
        layout::FieldEncoding::Bool { offset: 8 }
    );
    assert_eq!(
        compact_layout.fields[&f(3)].encoding,
        layout::FieldEncoding::Bool { offset: 9 }
    );

    for field_id in [f(1), f(2), f(3), f(4)] {
        let default_value = layout::decode_field(
            &default_layout.fields[&field_id],
            INTERLEAVED,
            field_id,
            &default_layout.defaults,
        )
        .unwrap();
        let compact_value = layout::decode_field(
            &compact_layout.fields[&field_id],
            INTERLEAVED,
            field_id,
            &compact_layout.defaults,
        )
        .unwrap();
        assert_eq!(default_value, compact_value, "重排不得改变字段默认值");
    }
}

#[test]
fn compact_layout_is_opt_in_and_locked_after_bind() {
    let definition = aligned_fixture();

    let mut default_world = World::new();
    let default_binding = DynamicWorld::bind(&mut default_world, &definition).unwrap();
    assert_eq!(
        default_binding.schema.layout_mode,
        DynamicLayoutMode::FieldIdOrder
    );
    assert_eq!(
        default_binding
            .schema
            .components
            .get(&INTERLEAVED)
            .map(|binding| match &binding.storage {
                StoragePlan::Dynamic(layout) => layout.fields[&f(1)].encoding,
                _ => unreachable!(),
            }),
        Some(layout::FieldEncoding::Bool { offset: 0 }),
        "未显式启用时保持原 FieldId 布局"
    );
    assert_eq!(
        DynamicWorld::enable_compact_layout(&mut default_world),
        Err(DynamicError::LayoutModeMismatch)
    );
    assert_eq!(
        DynamicWorld::set_layout_mode(&mut default_world, DynamicLayoutMode::FieldIdOrder),
        Err(DynamicError::LayoutModeMismatch)
    );
    let (probe, _) = default_binding
        .spawn_from_prototype(&mut default_world, "lab:aligned")
        .unwrap();
    assert_eq!(
        default_binding.read_field(&default_world, probe, INTERLEAVED, f(2)),
        Ok(DynamicValue::I32(42))
    );

    let mut compact_world = World::new();
    DynamicWorld::enable_compact_layout(&mut compact_world).unwrap();
    DynamicWorld::enable_compact_layout(&mut compact_world).unwrap();
    let compact_binding = DynamicWorld::bind(&mut compact_world, &definition).unwrap();
    assert_eq!(
        compact_binding.schema.layout_mode,
        DynamicLayoutMode::AlignedCompact
    );
    assert_eq!(compact_binding.schema.definition, definition);
    assert_eq!(
        compact_binding
            .schema
            .components
            .get(&INTERLEAVED)
            .map(|binding| match &binding.storage {
                StoragePlan::Dynamic(layout) => layout.fields[&f(1)].encoding,
                _ => unreachable!(),
            }),
        Some(layout::FieldEncoding::Bool { offset: 8 }),
        "显式启用后 World 使用按对齐重排布局"
    );
    let (compact_probe, compact_id) = compact_binding
        .spawn_from_prototype(&mut compact_world, "lab:aligned")
        .unwrap();
    let again = DynamicWorld::bind(&mut compact_world, &definition).unwrap();
    assert_eq!(
        again.read_field(&compact_world, compact_probe, INTERLEAVED, f(1)),
        Ok(DynamicValue::Bool(true))
    );
    assert!(!again
        .add_component(&mut compact_world, compact_probe, INTERLEAVED)
        .unwrap());
    assert_eq!(
        again
            .spawn_from_prototype(&mut compact_world, "lab:aligned")
            .unwrap()
            .1,
        StableEntityId(compact_id.0 + 1)
    );
    assert_eq!(
        DynamicWorld::enable_compact_layout(&mut compact_world),
        Err(DynamicError::LayoutModeMismatch)
    );
    assert_eq!(
        DynamicWorld::set_layout_mode(&mut compact_world, DynamicLayoutMode::FieldIdOrder),
        Err(DynamicError::LayoutModeMismatch)
    );
}

fn exercise_aligned_runtime(
    binding: &DynamicWorld,
    world: &mut World,
) -> (StableEntityId, Vec<EntitySnapshot>) {
    let (entity, id) = binding.spawn_from_prototype(world, "lab:aligned").unwrap();
    for (type_id, field_id, expected) in [
        (THERMAL, f(1), DynamicValue::I32(20000)),
        (THERMAL, f(2), DynamicValue::I32(20500)),
        (HEATER, f(1), DynamicValue::Bool(true)),
        (HEATER, f(2), DynamicValue::I32(250)),
        (INTERLEAVED, f(1), DynamicValue::Bool(true)),
        (INTERLEAVED, f(2), DynamicValue::I32(42)),
        (INTERLEAVED, f(3), DynamicValue::Bool(false)),
        (INTERLEAVED, f(4), DynamicValue::I32(7)),
    ] {
        assert_eq!(
            binding.read_field(world, entity, type_id, field_id),
            Ok(expected)
        );
    }

    for (type_id, field_id, value) in [
        (INTERLEAVED, f(1), FieldValue::Bool(false)),
        (INTERLEAVED, f(2), FieldValue::I32(-12)),
        (INTERLEAVED, f(3), FieldValue::Bool(true)),
        (INTERLEAVED, f(4), FieldValue::I32(33)),
        (HEATER, f(1), FieldValue::Bool(false)),
        (HEATER, f(2), FieldValue::I32(500)),
        (THERMAL, f(1), FieldValue::I32(12345)),
    ] {
        binding
            .write_field(world, entity, type_id, field_id, value)
            .unwrap();
    }
    assert_eq!(
        binding.read_field(world, entity, INTERLEAVED, f(2)),
        Ok(DynamicValue::I32(-12))
    );
    assert_eq!(
        binding.write_field(world, entity, INTERLEAVED, f(2), FieldValue::I32(51)),
        Err(DynamicError::OutOfRange {
            type_id: INTERLEAVED,
            field: f(2),
            value: 51,
            min: Some(-50),
            max: Some(50),
        })
    );

    assert!(binding
        .remove_component(world, entity, INTERLEAVED)
        .unwrap());
    assert!(!binding.has_component(world, entity, INTERLEAVED).unwrap());
    assert!(binding.has_component(world, entity, HEATER).unwrap());
    assert!(binding.has_component(world, entity, THERMAL).unwrap());
    assert_eq!(
        binding.read_field(world, entity, INTERLEAVED, f(2)),
        Err(DynamicError::MissingComponent {
            type_id: INTERLEAVED,
        })
    );
    assert_eq!(
        binding.read_field(world, entity, HEATER, f(2)),
        Ok(DynamicValue::I32(500))
    );
    assert_eq!(
        binding.read_field(world, entity, THERMAL, f(1)),
        Ok(DynamicValue::I32(12345))
    );

    assert!(binding.add_component(world, entity, INTERLEAVED).unwrap());
    assert_eq!(
        binding.read_field(world, entity, INTERLEAVED, f(1)),
        Ok(DynamicValue::Bool(true))
    );
    assert_eq!(
        binding.read_field(world, entity, INTERLEAVED, f(2)),
        Ok(DynamicValue::I32(42))
    );
    assert_eq!(
        binding.read_field(world, entity, INTERLEAVED, f(3)),
        Ok(DynamicValue::Bool(false))
    );
    assert_eq!(
        binding.read_field(world, entity, INTERLEAVED, f(4)),
        Ok(DynamicValue::I32(7))
    );

    assert!(binding.remove_component(world, entity, HEATER).unwrap());
    assert!(!binding.has_component(world, entity, HEATER).unwrap());
    assert!(binding.has_component(world, entity, INTERLEAVED).unwrap());
    assert!(binding.has_component(world, entity, THERMAL).unwrap());
    assert!(binding.add_component(world, entity, HEATER).unwrap());
    assert_eq!(
        binding.read_field(world, entity, HEATER, f(1)),
        Ok(DynamicValue::Bool(true))
    );
    assert_eq!(
        binding.read_field(world, entity, HEATER, f(2)),
        Ok(DynamicValue::I32(250))
    );
    binding
        .write_field(world, entity, INTERLEAVED, f(2), FieldValue::I32(-9))
        .unwrap();
    binding
        .write_field(world, entity, INTERLEAVED, f(1), FieldValue::Bool(false))
        .unwrap();

    let captured = binding.capture_entities(world).unwrap();
    (id, captured)
}

#[test]
fn compact_layout_matches_default_for_runtime_values_and_independent_components() {
    let definition = aligned_fixture();
    let mut reference = World::new();
    let reference_binding = DynamicWorld::bind(&mut reference, &definition).unwrap();
    let mut compact = World::new();
    DynamicWorld::enable_compact_layout(&mut compact).unwrap();
    let compact_binding = DynamicWorld::bind(&mut compact, &definition).unwrap();

    let (reference_id, reference_captured) =
        exercise_aligned_runtime(&reference_binding, &mut reference);
    let (compact_id, compact_captured) = exercise_aligned_runtime(&compact_binding, &mut compact);
    assert_eq!(reference_id, compact_id);
    assert_eq!(reference_captured, compact_captured);
    assert_eq!(reference_captured.len(), 1);
    assert_eq!(reference_captured[0].components.len(), 3);
    assert!(reference_captured[0]
        .components
        .iter()
        .all(|component| component.type_id != INTERLEAVED
            || component.fields.iter().any(|field| field.field_id == f(2)
                && field.value == crate::snapshot::FieldValue::I32(-9))));
    assert_eq!(
        reference_binding.schema.definition, compact_binding.schema.definition,
        "布局模式不得改变逻辑定义"
    );
}

#[test]
fn snapshots_round_trip_across_layouts_and_new_worlds() {
    let definition = aligned_fixture();
    let mut source = World::new();
    let source_binding = DynamicWorld::bind(&mut source, &definition).unwrap();
    let (first, first_id) = source_binding
        .spawn_from_prototype(&mut source, "lab:aligned")
        .unwrap();
    let (second, second_id) = source_binding
        .spawn_from_prototype(&mut source, "lab:aligned")
        .unwrap();
    source_binding
        .write_field(
            &mut source,
            first,
            INTERLEAVED,
            f(1),
            FieldValue::Bool(false),
        )
        .unwrap();
    source_binding
        .write_field(&mut source, first, INTERLEAVED, f(2), FieldValue::I32(-12))
        .unwrap();
    source_binding
        .write_field(
            &mut source,
            first,
            INTERLEAVED,
            f(3),
            FieldValue::Bool(true),
        )
        .unwrap();
    source_binding
        .write_field(&mut source, first, INTERLEAVED, f(4), FieldValue::I32(33))
        .unwrap();
    source_binding
        .remove_component(&mut source, second, THERMAL)
        .unwrap();
    source_binding
        .write_field(&mut source, second, HEATER, f(2), FieldValue::I32(777))
        .unwrap();
    let captured = source_binding.capture_entities(&source).unwrap();
    assert_eq!(captured.len(), 2);
    let snapshot = snapshot_of(captured.clone());
    let definition_bytes = snapshot.definition.clone();
    let next_entity_id = snapshot.next_entity_id;

    let mut compact = World::new();
    DynamicWorld::enable_compact_layout(&mut compact).unwrap();
    let compact_binding = DynamicWorld::bind(&mut compact, &definition).unwrap();
    assert_eq!(
        compact_binding.schema.definition, definition,
        "跨布局恢复不改变逻辑定义"
    );
    compact_binding
        .restore_entities(&mut compact, &snapshot)
        .unwrap();
    assert_eq!(
        compact_binding.capture_entities(&compact).unwrap(),
        captured
    );
    assert_eq!(snapshot.definition, definition_bytes);
    assert_eq!(snapshot.next_entity_id, next_entity_id);

    let restored_first = entity_with_stable_id(&compact, first_id);
    let restored_second = entity_with_stable_id(&compact, second_id);
    assert_eq!(
        compact_binding.read_field(&compact, restored_first, INTERLEAVED, f(1)),
        Ok(DynamicValue::Bool(false))
    );
    assert_eq!(
        compact_binding.read_field(&compact, restored_first, INTERLEAVED, f(2)),
        Ok(DynamicValue::I32(-12))
    );
    assert_eq!(
        compact_binding.read_field(&compact, restored_first, INTERLEAVED, f(3)),
        Ok(DynamicValue::Bool(true))
    );
    assert_eq!(
        compact_binding.read_field(&compact, restored_first, INTERLEAVED, f(4)),
        Ok(DynamicValue::I32(33))
    );
    assert!(compact_binding
        .has_component(&compact, restored_second, HEATER)
        .unwrap());
    assert!(!compact_binding
        .has_component(&compact, restored_second, THERMAL)
        .unwrap());
    assert!(compact_binding
        .add_component(&mut compact, restored_second, THERMAL)
        .unwrap());
    assert_eq!(
        compact_binding.read_field(&compact, restored_second, THERMAL, f(1)),
        Ok(DynamicValue::I32(20000))
    );

    compact_binding
        .write_field(
            &mut compact,
            restored_first,
            INTERLEAVED,
            f(2),
            FieldValue::I32(25),
        )
        .unwrap();
    compact_binding
        .remove_component(&mut compact, restored_first, HEATER)
        .unwrap();
    let second_captured = compact_binding.capture_entities(&compact).unwrap();
    let second_snapshot = snapshot_of(second_captured.clone());

    let mut reference = World::new();
    let reference_binding = DynamicWorld::bind(&mut reference, &definition).unwrap();
    reference_binding
        .restore_entities(&mut reference, &second_snapshot)
        .unwrap();
    assert_eq!(
        reference_binding.capture_entities(&reference).unwrap(),
        second_captured
    );
    let reference_first = entity_with_stable_id(&reference, first_id);
    assert_eq!(
        reference_binding.read_field(&reference, reference_first, INTERLEAVED, f(2)),
        Ok(DynamicValue::I32(25))
    );
    assert!(!reference_binding
        .has_component(&reference, reference_first, HEATER)
        .unwrap());
    assert_eq!(
        reference.get::<StableEntityId>(reference_first).copied(),
        Some(first_id)
    );

    let mut default_again = World::new();
    let default_again_binding = DynamicWorld::bind(&mut default_again, &definition).unwrap();
    default_again_binding
        .restore_entities(&mut default_again, &snapshot)
        .unwrap();
    assert_eq!(
        default_again_binding
            .capture_entities(&default_again)
            .unwrap(),
        captured
    );
    assert_eq!(
        default_again
            .get::<StableEntityId>(entity_with_stable_id(&default_again, second_id))
            .copied(),
        Some(second_id)
    );
}

#[test]
fn compact_layout_keeps_compiled_native_bindings_unchanged() {
    let compiled = compile_native::<NativeProbe>(probe_spec(), read_probe);
    let mut world = World::new();
    DynamicWorld::enable_compact_layout(&mut world).unwrap();
    let binding = DynamicWorld::bind_compiled(&mut world, &compiled).unwrap();
    assert_eq!(
        binding.schema.layout_mode,
        DynamicLayoutMode::AlignedCompact
    );
    let entity = world
        .spawn((
            StableEntityId(1),
            NativeProbe {
                count: 42,
                fail: false,
            },
        ))
        .id();
    assert!(binding
        .add_component(&mut world, entity, NATIVE_DYNAMIC)
        .unwrap());
    assert!(binding.has_component(&world, entity, NATIVE_PROBE).unwrap());
    assert_eq!(
        binding.read_field(&world, entity, NATIVE_PROBE, f(1)),
        Ok(DynamicValue::I32(42))
    );
    assert_eq!(
        binding.read_field(&world, entity, NATIVE_DYNAMIC, f(1)),
        Ok(DynamicValue::I32(7))
    );
    binding
        .write_field(
            &mut world,
            entity,
            NATIVE_DYNAMIC,
            f(1),
            FieldValue::I32(99),
        )
        .unwrap();
    assert_eq!(
        binding.read_field(&world, entity, NATIVE_DYNAMIC, f(1)),
        Ok(DynamicValue::I32(99))
    );
    assert!(binding
        .remove_component(&mut world, entity, NATIVE_DYNAMIC)
        .unwrap());
    assert!(binding.has_component(&world, entity, NATIVE_PROBE).unwrap());
    assert_eq!(
        binding.read_field(&world, entity, NATIVE_PROBE, f(1)),
        Ok(DynamicValue::I32(42))
    );
    assert_eq!(
        DynamicWorld::enable_compact_layout(&mut world),
        Err(DynamicError::LayoutModeMismatch)
    );
}
